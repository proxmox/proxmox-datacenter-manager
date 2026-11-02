//! Access to PVE tasks.

use anyhow::Error;
use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, list_subdirs_api_method,
};
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;

use pdm_api_types::remotes::{REMOTE_ID_SCHEMA, RemoteType};
use pdm_api_types::{
    NODE_SCHEMA, NativeUpid, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MANAGE, RemoteUpid,
    TASKLOG_DOWNLOAD_PARAM_SCHEMA, TASKLOG_LIMIT_PARAM_SCHEMA, may_read_task,
};

use super::{connect_to_remote, connect_to_remote_by_id, query_all_nodes};
use crate::acl::Access;
use crate::connection::PveClient;
use crate::context::PdmApplication;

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
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
    returns: {
        type: Array,
        description: "A list of tasks.",
        items: {
            type: pve_api_types::ListTasksResponse
        }
    },
)]
/// Get the list of tasks either for a specific node, or query all at once. When querying all
/// nodes, offline nodes and nodes whose request fails are left out.
async fn list_tasks(
    remote: String,
    node: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<pve_api_types::ListTasksResponse>, Error> {
    let access = Access::new(rpcenv, &app)?;
    access.check_audit(&["resource", &remote])?;
    let pve = super::connect_to_remote(access.remotes()?, &remote)?;
    if let Some(node) = node {
        Ok(visible_node_tasks(pve.as_ref(), &remote, &node, &access).await?)
    } else {
        let remote = remote.as_str();
        let access = &access;
        query_all_nodes(remote, &pve, |pve, node| async move {
            visible_node_tasks(pve.as_ref(), remote, &node, access).await
        })
        .await
    }
}

async fn visible_node_tasks(
    pve: &PveClient,
    remote: &str,
    node: &str,
    access: &Access,
) -> Result<Vec<pve_api_types::ListTasksResponse>, proxmox_client::Error> {
    // Preserve PVE's default page size, counting only tasks the caller can read.
    const LIMIT: usize = 50;
    let mut visible = Vec::new();
    let mut start = 0;
    loop {
        let page = pve
            .get_task_list(
                node,
                pve_api_types::ListTasks {
                    start: Some(start),
                    limit: Some(LIMIT as u64),
                    ..Default::default()
                },
            )
            .await?;
        let count = page.len();
        visible.extend(
            page.into_iter()
                .filter(|row| {
                    row.upid.parse().is_ok_and(|task| {
                        may_read_task(remote, &row.upid, &NativeUpid::PveUpid(task), |path| {
                            access.may_audit(path)
                        })
                    })
                })
                .take(LIMIT - visible.len()),
        );
        if count < LIMIT || visible.len() == LIMIT {
            return Ok(visible);
        }
        start += count as u64;
    }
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
/// Stop a task on a Proxmox VE instance.
async fn stop_task(remote: String, upid: RemoteUpid) -> Result<(), Error> {
    crate::api::verify_upid(&remote, RemoteType::Pve, &upid)?;

    let pve_upid = upid.pve_upid()?;
    let client = connect_to_remote_by_id(upid.remote())?;

    Ok(client.stop_task(&pve_upid.node, upid.upid()).await?)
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
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on the guest for its power, migration, configuration \
            and snapshot tasks, or on the node for other tasks.",
    },
    returns: { type: pve_api_types::TaskStatus },
)]
/// Get the status of a task from a Proxmox VE instance.
async fn read_task_status(
    remote: String,
    upid: RemoteUpid,
    wait: bool,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<pve_api_types::TaskStatus, Error> {
    let access = Access::new(rpcenv, &app)?;
    check_task_read_privs(&access, &remote, &upid)?;
    let client = connect_to_remote(access.remotes()?, &remote)?;
    let status = wait_for_task_status(client.as_ref(), &upid, wait).await?;
    if !status.is_running() {
        crate::remote_tasks::refresh_task::refresh_remote_if_task_active(upid);
    }
    Ok(status)
}

/// Get the status of a task without checking the privileges of a caller.
pub async fn get_task_status(
    remote: String,
    upid: RemoteUpid,
    wait: bool,
) -> Result<pve_api_types::TaskStatus, Error> {
    crate::api::verify_upid(&remote, RemoteType::Pve, &upid)?;
    let client = connect_to_remote_by_id(upid.remote())?;
    wait_for_task_status(client.as_ref(), &upid, wait).await
}

async fn wait_for_task_status(
    client: &PveClient,
    upid: &RemoteUpid,
    wait: bool,
) -> Result<pve_api_types::TaskStatus, Error> {
    let pve_upid = upid.pve_upid()?;
    loop {
        let status = client.get_task_status(&pve_upid.node, upid.upid()).await?;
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
                // Proxmox VE skips this many lines, PBS and PDM itself start at this line number.
                description: "Number of lines to skip when reading the task log.",
                type: Integer,
                minimum: 0,
                default: 0,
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
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on the guest for its power, migration, configuration \
            and snapshot tasks, or on the node for other tasks.",
    },
    returns: {
        type: Array,
        items: {
            type: pve_api_types::TaskLogLine,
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
    #[state] app: PdmApplication,
) -> Result<Vec<pve_api_types::TaskLogLine>, Error> {
    let access = Access::new(rpcenv, &app)?;
    check_task_read_privs(&access, &remote, &upid)?;

    let pve_upid = upid.pve_upid()?;
    let client = connect_to_remote(access.remotes()?, &remote)?;

    let response = client
        .get_task_log(&pve_upid.node, upid.upid(), download, limit, start)
        .await?;

    for (key, value) in response.attribs {
        rpcenv[&key] = value;
    }

    Ok(response.data)
}

fn check_task_read_privs(access: &Access, remote: &str, upid: &RemoteUpid) -> Result<(), Error> {
    crate::api::verify_upid(remote, RemoteType::Pve, upid)?;
    if !may_read_task(remote, upid.upid(), &upid.native_upid()?, |path| {
        access.may_audit(path)
    }) {
        http_bail!(FORBIDDEN, "permission check failed");
    }
    Ok(())
}
