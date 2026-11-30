//! Access to PVE tasks.

use anyhow::Error;
use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, list_subdirs_api_method,
};
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;

use pdm_api_types::remotes::{REMOTE_ID_SCHEMA, RemoteType};
use pdm_api_types::{
    NODE_SCHEMA, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MANAGE, RemoteUpid,
    TASKLOG_DOWNLOAD_PARAM_SCHEMA, TASKLOG_LIMIT_PARAM_SCHEMA,
};
use pve_api_types::PveUpid;

use super::{connect_to_remote_by_id, query_all_nodes};
use crate::acl::ResourceAudit;
use crate::connection::PveClient;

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
) -> Result<Vec<pve_api_types::ListTasksResponse>, Error> {
    let audit = ResourceAudit::new(rpcenv)?;
    let pve = connect_to_remote_by_id(&remote)?;
    if let Some(node) = node {
        Ok(visible_node_tasks(pve.as_ref(), &remote, &node, &audit).await?)
    } else {
        let remote = remote.as_str();
        let audit = &audit;
        query_all_nodes(remote, &pve, |pve, node| async move {
            visible_node_tasks(pve.as_ref(), remote, &node, audit).await
        })
        .await
    }
}

async fn visible_node_tasks(
    pve: &PveClient,
    remote: &str,
    node: &str,
    audit: &ResourceAudit,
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
                        may_read_task(remote, &row.upid, &task, |path| audit.allows(path))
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
) -> Result<pve_api_types::TaskStatus, Error> {
    check_task_read_privs(&remote, &upid, rpcenv)?;
    let status = get_task_status(remote, upid.clone(), wait).await?;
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

    let pve_upid = upid.pve_upid()?;
    let client = connect_to_remote_by_id(upid.remote())?;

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
) -> Result<Vec<pve_api_types::TaskLogLine>, Error> {
    check_task_read_privs(&remote, &upid, rpcenv)?;
    crate::api::verify_upid(&remote, RemoteType::Pve, &upid)?;

    let pve_upid = upid.pve_upid()?;
    let client = connect_to_remote_by_id(upid.remote())?;

    let response = client
        .get_task_log(&pve_upid.node, upid.upid(), download, limit, start)
        .await?;

    for (key, value) in response.attribs {
        rpcenv[&key] = value;
    }

    Ok(response.data)
}

/// Types of the power, migration, configuration and snapshot tasks of a guest, for which Proxmox VE
/// uses the VMID of the guest as worker ID.
const GUEST_TASK_TYPES: &[&str] = &[
    "hamigrate",
    "hastart",
    "hastop",
    "qmconfig",
    "qmdelsnapshot",
    "qmigrate",
    "qmpause",
    "qmreboot",
    "qmreset",
    "qmresume",
    "qmrollback",
    "qmshutdown",
    "qmsnapshot",
    "qmstart",
    "qmstop",
    "qmsuspend",
    "vzdelsnapshot",
    "vzmigrate",
    "vzreboot",
    "vzrollback",
    "vzshutdown",
    "vzsnapshot",
    "vzstart",
    "vzstop",
];

/// Get the VMID of the guest a task acted on, if it is one of the guest tasks listed above.
pub(crate) fn guest_task_vmid(task: &PveUpid) -> Option<u32> {
    if !GUEST_TASK_TYPES.contains(&task.worker_type.as_str()) {
        return None;
    }
    let id = task.worker_id.as_deref()?;
    let vmid: u32 = id.parse().ok()?;
    (vmid.to_string() == id).then_some(vmid)
}

pub(crate) fn may_read_task(
    remote: &str,
    raw: &str,
    task: &PveUpid,
    allows: impl Fn(&[&str]) -> bool,
) -> bool {
    // Only authorize the spelling used by PVE to look up the task.
    if task.to_string() != raw {
        return false;
    }
    match guest_task_vmid(task) {
        Some(vmid) => allows(&["resource", remote, "guest", &vmid.to_string()]),
        None => allows(&["resource", remote, "node", &task.node]),
    }
}

fn check_task_read_privs(
    remote: &str,
    upid: &RemoteUpid,
    rpcenv: &dyn RpcEnvironment,
) -> Result<(), Error> {
    let audit = ResourceAudit::new(rpcenv)?;
    crate::api::verify_upid(remote, RemoteType::Pve, upid)?;
    if !may_read_task(remote, upid.upid(), &upid.pve_upid()?, |path| {
        audit.allows(path)
    }) {
        http_bail!(FORBIDDEN, "permission check failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY};

    fn guest_task_vmid(raw: &str) -> Option<u32> {
        super::guest_task_vmid(&raw.parse().unwrap())
    }

    fn may_read_task(remote: &str, raw: &str, privs: impl Fn(&[&str]) -> u64) -> bool {
        raw.parse().is_ok_and(|task| {
            super::may_read_task(remote, raw, &task, |path| {
                privs(path) & PRIV_RESOURCE_AUDIT != 0
            })
        })
    }

    fn upid(worker_type: &str, worker_id: &str) -> String {
        format!("UPID:pve1:0012ABCD:0A1B2C3D:6AFA9280:{worker_type}:{worker_id}:root@pam!pdm:")
    }

    #[test]
    fn guest_tasks_are_identified_by_type_and_vmid() {
        assert_eq!(guest_task_vmid(&upid("qmstart", "100")), Some(100));
        assert_eq!(guest_task_vmid(&upid("vzmigrate", "4321")), Some(4321));
        assert_eq!(guest_task_vmid(&upid("hastop", "100")), Some(100));

        // tasks of other kinds, even if their ID is a VMID
        assert_eq!(guest_task_vmid(&upid("vzdump", "100")), None);
        assert_eq!(guest_task_vmid(&upid("qmclone", "100")), None);
        assert_eq!(guest_task_vmid(&upid("aptupdate", "")), None);

        // IDs that are not written as a VMID
        assert_eq!(guest_task_vmid(&upid("qmstart", "")), None);
        assert_eq!(guest_task_vmid(&upid("qmstart", "0100")), None);
        assert_eq!(guest_task_vmid(&upid("qmstart", "vm100")), None);
        assert_eq!(guest_task_vmid(&upid("qmstart", r"1\x300")), None);

        for raw in [
            "UPID:pve1:0012abcd:0A1B2C3D:6AFA9280:qmstart:100:root@pam:",
            "UPID:pve1:qmstart:100:",
            "UPID:pve1:FFFFFFFF:0A1B2C3D:6AFA9280:qmstart:100:root@pam:",
        ] {
            assert!(!may_read_task("remote", raw, |_| PRIV_RESOURCE_AUDIT));
        }
    }

    #[test]
    fn guest_auditors_read_only_the_guest_tasks_of_their_guest() {
        let guest_auditor = |path: &[&str]| match path {
            ["resource", "remote", "guest", "100"] => PRIV_RESOURCE_AUDIT,
            _ => 0,
        };
        assert!(may_read_task(
            "remote",
            &upid("qmstart", "100"),
            guest_auditor
        ));
        assert!(!may_read_task(
            "remote",
            &upid("qmstart", "101"),
            guest_auditor
        ));
        assert!(!may_read_task(
            "remote",
            &upid("vzdump", "100"),
            guest_auditor
        ));
        assert!(!may_read_task(
            "other",
            &upid("qmstart", "100"),
            guest_auditor
        ));

        let remote_auditor = |path: &[&str]| match path {
            ["resource", "remote", ..] => PRIV_RESOURCE_AUDIT,
            _ => 0,
        };
        assert!(may_read_task("remote", &upid("vzdump", ""), remote_auditor));
        assert!(may_read_task(
            "remote",
            &upid("qmstart", "101"),
            remote_auditor
        ));

        let restricted = |path: &[&str]| match path {
            ["resource", "remote", "guest", "100"] | ["resource", "remote", "node", "pve1"] => 0,
            _ => PRIV_RESOURCE_AUDIT,
        };
        assert!(!may_read_task(
            "remote",
            &upid("qmstart", "100"),
            restricted
        ));
        assert!(may_read_task("remote", &upid("qmstart", "101"), restricted));
        assert!(!may_read_task("remote", &upid("aptupdate", ""), restricted));

        let no_audit = |_: &[&str]| PRIV_RESOURCE_MODIFY;
        assert!(!may_read_task("remote", &upid("qmstart", "100"), no_audit));
    }
}
