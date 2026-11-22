use std::collections::HashMap;

use anyhow::{Context, Error, format_err};

use pdm_api_types::{
    Authid, NODE_SCHEMA, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY, REMOTE_TASK_VMID_SCHEMA,
    RemoteUpid, RunningMigration, TaskCount, TaskFilters, TaskListItem, TaskStateType,
    TaskStatistics, UPID, VIEW_ID_SCHEMA, remotes::REMOTE_ID_SCHEMA,
};
use proxmox_access_control::CachedUserInfo;
use proxmox_rest_server::WorkerTask;
use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, list_subdirs_api_method,
};
use proxmox_schema::{api, param_bail};
use proxmox_sortable_macro::sortable;

use crate::api::pve::tasks::may_read_task;
use crate::connection::ensure_remote_enabled;
use crate::remote_tasks::{self, TaskScope};

use super::{get_remote, remotes_to_refresh};

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    ("list", &Router::new().get(&API_METHOD_LIST_TASKS)),
    (
        "migrations",
        &Router::new().get(&API_METHOD_LIST_RUNNING_MIGRATIONS)
    ),
    (
        "statistics",
        &Router::new().get(&API_METHOD_TASK_STATISTICS)
    ),
    (
        "refresh",
        &Router::new().post(&API_METHOD_REFRESH_REMOTE_TASKS)
    )
]);

#[api(
    access: {
        permission: &Permission::Anybody,
        description: "Resource.Audit privileges on /resource/{remote} are needed to list tasks \
            from a given remote. With a remote and a guest ID, Resource.Audit on \
            /resource/{remote}/guest/{vmid} suffices to list the power, migration, configuration \
            and snapshot tasks of the guest."
    },
    input: {
        properties: {
            filters: {
                type: TaskFilters,
                flatten: true,
            },
            remote: {
                schema: REMOTE_ID_SCHEMA,
                optional: true,
            },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: {
                schema: REMOTE_TASK_VMID_SCHEMA,
                optional: true,
            },
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },

        },
    },
    returns: {
        type: Array,
        description: "A list of tasks for all remotes.",
        items: {
            type: TaskListItem
        }
    },
)]
/// Get the list of tasks for all remotes.
///
/// With `node`, only the tasks that ran on a node with this name are listed. With `vmid` and a
/// remote, only the tasks of the guest with this ID are listed, that is, the Proxmox VE tasks with
/// the guest ID as their ID, like the task history of a guest in Proxmox VE.
async fn list_tasks(
    filters: TaskFilters,
    remote: Option<String>,
    node: Option<String>,
    vmid: Option<u32>,
    view: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<TaskListItem>, Error> {
    if vmid.is_some() && remote.is_none() {
        param_bail!(
            "vmid",
            format_err!("requires a remote, as guest IDs are unique only within a remote")
        );
    }

    let auth_id = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    if let Some(view) = &view {
        user_info.check_privs(&auth_id, &["view", view], PRIV_RESOURCE_AUDIT, false)?;
    }

    let guest_list = vmid.is_some();
    let check_privs = move |upid: &RemoteUpid| {
        may_list_task(upid, guest_list, |path| {
            user_info.lookup_privs(&auth_id, path)
        })
    };

    let scope = TaskScope { node, vmid };
    let tasks = remote_tasks::get_tasks(filters, remote, scope, check_privs, view).await?;

    Ok(tasks)
}

/// Auditors of a remote see all of its tasks. In the task list of a guest, the auditors of the
/// guest also see its tasks that they may read, so that they can find the tasks they started.
fn may_list_task(upid: &RemoteUpid, guest_list: bool, privs: impl Fn(&[&str]) -> u64) -> bool {
    if guest_list {
        may_read_task(upid.remote(), upid.upid(), privs)
    } else {
        privs(&["resource", upid.remote()]) & PRIV_RESOURCE_AUDIT != 0
    }
}

#[api(
    access: {
        permission: &Permission::Anybody,
        description: "Resource.Audit privileges on /resource/{remote} are needed to list the \
            migrations from a given remote, and on the target remote to include the target. With a \
            view, Resource.Audit on /view/{view} is needed, and the view must include the source \
            node to list a migration and also the target node to include its destination."
    },
    input: {
        properties: {
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
        },
    },
    returns: {
        type: Array,
        description: "The running guest migrations.",
        items: {
            type: RunningMigration
        }
    },
)]
/// List the running guest migrations of all remotes, and where they go if known.
async fn list_running_migrations(
    view: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<RunningMigration>, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    if let Some(view) = &view {
        user_info.check_privs(&auth_id, &["view", view], PRIV_RESOURCE_AUDIT, false)?;
    }

    let check_privs = move |remote_name: &str| {
        user_info
            .check_privs(
                &auth_id,
                &["resource", remote_name],
                PRIV_RESOURCE_AUDIT,
                false,
            )
            .is_ok()
    };

    remote_tasks::migrations::running_migrations(view, check_privs).await
}

#[api(
    access: {
        permission: &Permission::Anybody,
        description: "Resource.Audit privileges on /resource/{remote} are needed to list tasks from a given remote."
    },
    input: {
        properties: {
            filters: {
                type: TaskFilters,
                flatten: true,
            },
            remote: {
                schema: REMOTE_ID_SCHEMA,
                optional: true,
            },
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
        },
    },
    returns: { type: TaskStatistics }
)]
/// Get task statistics for the specified filters.
async fn task_statistics(
    filters: TaskFilters,
    remote: Option<String>,
    view: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<TaskStatistics, Error> {
    let auth_id = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    if let Some(view) = &view {
        user_info.check_privs(&auth_id, &["view", view], PRIV_RESOURCE_AUDIT, false)?;
    }

    let check_privs = move |upid: &RemoteUpid| {
        user_info
            .check_privs(
                &auth_id,
                &["resource", upid.remote()],
                PRIV_RESOURCE_AUDIT,
                false,
            )
            .is_ok()
    };

    let tasks =
        remote_tasks::get_tasks(filters, remote, TaskScope::default(), check_privs, view).await?;

    let mut by_type: HashMap<String, TaskCount> = HashMap::new();
    let mut by_remote: HashMap<String, TaskCount> = HashMap::new();

    for task in tasks {
        let status: TaskStateType = match task.status.as_deref() {
            Some(status) => TaskStateType::new_from_str(status),
            None => continue,
        };
        let entry = by_type.entry(task.worker_type).or_default();
        match status {
            TaskStateType::OK => entry.ok += 1,
            TaskStateType::Warning => entry.warning += 1,
            TaskStateType::Error => entry.error += 1,
            TaskStateType::Unknown => entry.unknown += 1,
        }

        let remote = match task.upid.parse::<RemoteUpid>() {
            Ok(upid) => upid.remote().to_owned(),
            Err(_) => continue,
        };

        let entry = by_remote.entry(remote).or_default();
        match status {
            TaskStateType::OK => entry.ok += 1,
            TaskStateType::Warning => entry.warning += 1,
            TaskStateType::Error => entry.error += 1,
            TaskStateType::Unknown => entry.unknown += 1,
        }
    }

    Ok(TaskStatistics { by_type, by_remote })
}

#[api(
    input: {
        properties: {
            remotes: {
                description: "Optional list of remotes to fetch tasks from.",
                optional: true,
                type: Array,
                min_length: 1,
                items: {
                    schema: REMOTE_ID_SCHEMA,
                },
            },
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Resource.Modify privileges are needed on /resource/{remote}",
    },
    returns: { type: UPID }
)]
/// Refresh remote tasks cache.
///
/// If `remotes` is provided, tasks will only be fetched from the provided remotes.
/// `Resource.Modify` permissions on `/resource/{remote}` are needed for every remote provided this way.
///
/// If `remotes` is not provided, then all remotes for which the user has appropriate permissions are considered.
pub fn refresh_remote_tasks(
    remotes: Option<Vec<String>>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<UPID, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;

    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let remotes = if let Some(remotes) = remotes {
        let mut configs = Vec::new();

        for remote in &remotes {
            if user_info
                .check_privs(&auth_id, &["resource", remote], PRIV_RESOURCE_MODIFY, false)
                .is_err()
            {
                http_bail!(FORBIDDEN, "user has no access to this remote");
            }
            let remote = get_remote(&config, remote)?;
            ensure_remote_enabled(remote)?;
            configs.push(remote.clone());
        }
        configs
    } else {
        remotes_to_refresh(config, &user_info, &auth_id)?
    };

    let upid_str = WorkerTask::spawn(
        "refresh-remote-tasks",
        None,
        auth_id.to_string(),
        true,
        |_worker| async {
            remote_tasks::refresh_task::refresh_taskcache(remotes).await?;
            Ok(())
        },
    )?;

    upid_str.parse()
}

#[cfg(test)]
mod tests {
    use pdm_api_types::{PRIV_RESOURCE_AUDIT, RemoteUpid};

    use super::may_list_task;

    fn task(worker_type: &str, worker_id: &str) -> RemoteUpid {
        let upid =
            format!("UPID:pve1:0012ABCD:0A1B2C3D:6AFA9280:{worker_type}:{worker_id}:root@pam!pdm:");
        RemoteUpid::try_from(("remote", upid.as_str())).unwrap()
    }

    #[test]
    fn guest_auditors_list_only_the_guest_tasks_of_their_guest() {
        let guest_auditor = |path: &[&str]| match path {
            ["resource", "remote", "guest", "100"] => PRIV_RESOURCE_AUDIT,
            _ => 0,
        };
        assert!(may_list_task(&task("qmstart", "100"), true, guest_auditor));
        assert!(may_list_task(
            &task("vzsnapshot", "100"),
            true,
            guest_auditor
        ));
        // a backup of the guest is no guest task, and another guest is not theirs
        assert!(!may_list_task(&task("vzdump", "100"), true, guest_auditor));
        assert!(!may_list_task(&task("qmstart", "101"), true, guest_auditor));
        // the task list of the remote stays empty for them
        assert!(!may_list_task(
            &task("qmstart", "100"),
            false,
            guest_auditor
        ));

        let remote_auditor = |path: &[&str]| match path {
            ["resource", "remote", ..] => PRIV_RESOURCE_AUDIT,
            _ => 0,
        };
        for guest_list in [true, false] {
            assert!(may_list_task(
                &task("vzdump", "100"),
                guest_list,
                remote_auditor
            ));
            assert!(may_list_task(
                &task("qmstart", "101"),
                guest_list,
                remote_auditor
            ));
        }
        assert!(may_list_task(&task("aptupdate", ""), false, remote_auditor));
    }
}
