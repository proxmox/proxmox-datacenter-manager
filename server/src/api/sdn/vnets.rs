use std::collections::HashSet;

use anyhow::{Context, Error};

use pbs_api_types::REMOTE_ID_SCHEMA;
use pdm_api_types::{
    Authid, PRIV_RESOURCE_AUDIT,
    remotes::RemoteType,
    sdn::{CreateVnetRemote, ListVnet, SDN_ID_SCHEMA, VXLAN_ID_SCHEMA},
};
use proxmox_access_control::CachedUserInfo;
use proxmox_rest_server::WorkerTask;
use proxmox_router::{Permission, Router, RpcEnvironment, http_bail};
use proxmox_schema::api;
use pve_api_types::{CreateVnet, SdnVnetType};

use crate::{api::remotes::RemoteIterator, context::PdmApplication};
use crate::{parallel_fetcher::ParallelFetcher, sdn_client::LockedSdnClients};

pub const ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_VNETS)
    .post(&API_METHOD_CREATE_VNET);

#[api(
    input: {
        properties: {
            pending: {
                type: Boolean,
                optional: true,
                description: "Include a list of attributes whose changes are currently pending.",
            },
            running: {
                type: Boolean,
                optional: true,
                description: "If true shows the running configuration, otherwise the pending configuration.",
            },
            remotes: {
                type: Array,
                optional: true,
                description: "Only return controllers from the specified remotes.",
                items: {
                    schema: REMOTE_ID_SCHEMA,
                }
            },
        }
    },
    returns: {
        type: Array,
        description: "Get a list of controllers fitting the filtering criteria.",
        items: {
            type: ListVnet,
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "The user needs to have at least the `Resource.Audit` privilege under `/resource`.
        Only vnets from remotes for which the user has `Resource.Audit` on `/resource/{remote_name}`
        will be included in the returned list."
    }
)]
/// Query VNets of PVE remotes with optional filtering options
pub async fn list_vnets(
    pending: Option<bool>,
    running: Option<bool>,
    remotes: Option<HashSet<String>>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<ListVnet>, Error> {
    let user_info = CachedUserInfo::new()?;

    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    if !user_info.any_privs_below(&auth_id, &["resource"], PRIV_RESOURCE_AUDIT)? {
        http_bail!(FORBIDDEN, "user has no access to resources");
    }

    let mut iter = RemoteIterator::new(app.remote_config())?
        .remote_type(RemoteType::Pve)
        .any_privs(&user_info, &auth_id, PRIV_RESOURCE_AUDIT);
    if let Some(ref filter) = remotes {
        iter = iter.name_filter(filter);
    }

    let mut vnets = Vec::new();
    let fetcher = ParallelFetcher::new(app, (pending, running));

    let results = fetcher
        .do_for_all_remotes(iter.into_remotes(), async |args| {
            Ok(args
                .pdm_application()
                .client_factory()
                .make_pve_client(args.remote())?
                .list_vnets(args.context().0, args.context().1)
                .await?)
        })
        .await;

    for remote_response in results {
        let remote = remote_response.remote().to_string();

        match remote_response.into_data() {
            Ok(vnets_on_this_remote) => {
                vnets.extend(vnets_on_this_remote.into_iter().map(|vnet| ListVnet {
                    remote: remote.clone(),
                    vnet,
                }))
            }
            Err(error) => {
                log::error!(
                    "could not fetch vnets from remote {}: {}",
                    remote,
                    crate::remote_error::describe_error(&error)
                )
            }
        }
    }

    Ok(vnets)
}

#[api(
    input: {
        properties: {
            vnet: { schema: SDN_ID_SCHEMA },
            tag: { schema: VXLAN_ID_SCHEMA, optional: true },
            remotes: {
                type: Array,
                min_length: 1,
                description: "List of remotes with the zone in which the VNet should get created.",
                items: {
                    type: CreateVnetRemote,
                }
            },
        },
    },
    returns: { schema: pdm_api_types::UPID_SCHEMA },
    access: {
        permission: &Permission::Anybody,
        description: "The user needs `Resource.Modify` on `/resource/{remote}` for every remote in `remotes`.",
    },
)]
/// Create a VNet across multiple remotes
async fn create_vnet(
    vnet: String,
    tag: Option<u32>,
    remotes: Vec<CreateVnetRemote>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<String, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    super::check_remotes_modify(
        &auth_id,
        remotes.iter().map(|remote| remote.remote.as_str()),
    )?;

    let upid = WorkerTask::spawn(
        "create_vnet",
        None,
        auth_id.to_string(),
        false,
        move |_worker| async move {
            LockedSdnClients::from_remote_names(
                remotes
                    .into_iter()
                    .map(|remote| (remote.remote.clone(), remote)),
                false,
            )
            .await?
            .for_each(async move |client, ctx| {
                proxmox_log::info!("creating vnet {} on remote {}", vnet, ctx.remote_id());

                let params = CreateVnet {
                    alias: None,
                    isolate_ports: None,
                    tag,
                    ty: Some(SdnVnetType::Vnet),
                    vlanaware: None,
                    vnet: vnet.to_string(),
                    zone: ctx.data().zone.clone(),
                    lock_token: None,
                };

                client.create_vnet(params).await
            })
            .await?
            .apply_and_release()
            .await
        },
    )?;

    Ok(upid)
}
