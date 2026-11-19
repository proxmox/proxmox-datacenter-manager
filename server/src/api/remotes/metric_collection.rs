use anyhow::{Context, Error};

use proxmox_access_control::CachedUserInfo;
use proxmox_router::{Permission, Router, RpcEnvironment, SubdirMap};
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;

use pdm_api_types::{
    Authid, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY, RemoteMetricCollectionStatus,
    remotes::REMOTE_ID_SCHEMA,
};

use crate::{connection::ensure_remote_enabled, metric_collection};

use super::get_remote;

pub const ROUTER: Router = Router::new().subdirs(SUBDIRS);

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    (
        "trigger",
        &Router::new().post(&API_METHOD_TRIGGER_METRIC_COLLECTION)
    ),
    (
        "status",
        &Router::new().get(&API_METHOD_GET_METRIC_COLLECTION_STATUS)
    ),
]);

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "The user needs `Resource.Modify` on `/resource/{remote}`, or on `/resource` if no remote is passed.",
    },
)]
/// Trigger metric collection for a provided remote or for all authorized remotes if omitted.
pub async fn trigger_metric_collection(
    remote: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;
    let remotes = match remote {
        Some(remote) => {
            user_info.check_privs(
                &auth_id,
                &["resource", &remote],
                PRIV_RESOURCE_MODIFY,
                false,
            )?;
            let (config, _) = pdm_config::remotes::config()?;
            ensure_remote_enabled(get_remote(&config, &remote)?)?;
            vec![remote]
        }
        None => {
            user_info.check_privs(&auth_id, &["resource"], PRIV_RESOURCE_MODIFY, false)?;
            super::RemoteIterator::new(pdm_config::remotes::instance())?
                .all_privs(&user_info, &auth_id, PRIV_RESOURCE_MODIFY)
                .into_names()
                .collect()
        }
    };

    metric_collection::trigger_remote_metric_collection(remotes, false).await?;

    Ok(())
}

#[api(
    returns: {
        type: Array,
        description: "A list of metric collection statuses.",
        items: {
            type: RemoteMetricCollectionStatus,
        }
    },
    access: {
        permission: &Permission::Anybody,
        description: "Only remotes on which the user has `Resource.Audit` are listed.",
    },
)]
/// Read metric collection status.
fn get_metric_collection_status(
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<RemoteMetricCollectionStatus>, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let mut status = metric_collection::remote_metric_collection_status()?;
    status.retain(|status| {
        user_info.lookup_privs(&auth_id, &["resource", &status.remote]) & PRIV_RESOURCE_AUDIT != 0
    });
    Ok(status)
}
