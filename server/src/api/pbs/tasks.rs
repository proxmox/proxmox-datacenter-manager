//! Access to PBS tasks.

use anyhow::Error;

use proxmox_router::{Permission, Router, RpcEnvironment, SubdirMap, list_subdirs_api_method};
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;

use pdm_api_types::remotes::{REMOTE_ID_SCHEMA, RemoteType};
use pdm_api_types::{
    PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MANAGE, RemoteUpid, TASKLOG_DOWNLOAD_PARAM_SCHEMA,
    TASKLOG_LIMIT_PARAM_SCHEMA, TASKLOG_START_PARAM_SCHEMA,
};

use crate::pbs_client;

pub const ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_TASKS)
    .match_all("upid", &UPID_API_ROUTER);

pub const UPID_API_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(UPID_API_SUBDIRS))
    .delete(&API_METHOD_STOP_TASK)
    .subdirs(UPID_API_SUBDIRS);

#[sortable]
const UPID_API_SUBDIRS: SubdirMap = &sorted!([
    ("log", &Router::new().get(&API_METHOD_READ_TASK_LOG)),
    ("status", &Router::new().get(&API_METHOD_READ_TASK_STATUS)),
]);

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        },
    },
    access: {
        // FIXME: fine-grained task filtering?
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
    returns: {
        type: Array,
        description:"A list of tasks.",
        items: { type: pbs_api_types::TaskListItem },
    },
)]
/// Get the list of tasks.
async fn list_tasks(remote: String) -> Result<Vec<pbs_api_types::TaskListItem>, Error> {
    let client = pbs_client::connect_to_remote_by_id(&remote)?;

    Ok(client.get_task_list(Default::default()).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            upid: { type: RemoteUpid },
        },
    },
    access: {
        // FIXME: fine-grained task filtering?
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Stop a task on a Proxmox Backup Server instance.
async fn stop_task(remote: String, upid: RemoteUpid) -> Result<(), Error> {
    crate::api::verify_upid(&remote, RemoteType::Pbs, &upid)?;

    let client = pbs_client::connect_to_remote_by_id(upid.remote())?;

    Ok(client.stop_task(upid.upid()).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            upid: { type: RemoteUpid },
            wait: {
                description: "wait for the task to finish before returning its result",
                type: Boolean,
                optional: true,
                default: false,
            },
        },
    },
    access: {
        // FIXME: fine-grained task filtering?
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
    returns: { type: pdm_api_types::pbs::TaskStatus },
)]
/// Get the status of a task from a Proxmox Backup Server instance.
async fn read_task_status(
    remote: String,
    upid: RemoteUpid,
    wait: bool,
) -> Result<pdm_api_types::pbs::TaskStatus, Error> {
    let status = get_task_status(remote, upid.clone(), wait).await?;
    if !status.is_running() {
        crate::remote_tasks::refresh_task::refresh_remote_if_task_active(upid);
    }
    Ok(status)
}

/// Get the status of a task from a Proxmox Backup Server instance without triggering a cache refresh.
pub async fn get_task_status(
    remote: String,
    upid: RemoteUpid,
    wait: bool,
) -> Result<pdm_api_types::pbs::TaskStatus, Error> {
    crate::api::verify_upid(&remote, RemoteType::Pbs, &upid)?;

    let client = pbs_client::connect_to_remote_by_id(upid.remote())?;

    loop {
        let status = client.get_task_status(upid.upid()).await?;
        if !wait || !status.is_running() {
            break Ok(status);
        }
        tokio::time::sleep(crate::api::REMOTE_TASK_POLL_INTERVAL).await;
    }
}

// FIXME: make *actually* streaming with router support!
#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            upid: { type: RemoteUpid },
            start: {
                schema: TASKLOG_START_PARAM_SCHEMA,
                optional: true,
            },
            limit: {
                schema: TASKLOG_LIMIT_PARAM_SCHEMA,
                optional: true,
            },
            download: {
                schema: TASKLOG_DOWNLOAD_PARAM_SCHEMA,
                optional: true,
            }
        },
    },
    access: {
        // FIXME: fine-grained task filtering?
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
    returns: {
        type: Array,
        items: {
            type: pbs_client::TaskLogLine,
        },
        description: "Array of task log lines",
    },
)]
/// Read a task log.
async fn read_task_log(
    remote: String,
    upid: RemoteUpid,
    download: Option<bool>,
    start: Option<u64>,
    limit: Option<u64>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<pbs_client::TaskLogLine>, Error> {
    crate::api::verify_upid(&remote, RemoteType::Pbs, &upid)?;

    let client = pbs_client::connect_to_remote_by_id(&remote)?;

    let response = client
        .get_task_log(upid.upid(), download, limit, start)
        .await?;

    for (key, value) in response.attribs {
        rpcenv[&key] = value;
    }

    Ok(response.data)
}
