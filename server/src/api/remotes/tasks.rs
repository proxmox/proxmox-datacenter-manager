use std::collections::HashMap;

use anyhow::{Context, Error, format_err};

use pdm_api_types::{
    Authid, NODE_SCHEMA, PRIV_RESOURCE_MODIFY, REMOTE_TASK_VMID_SCHEMA, RemoteUpid,
    RunningMigration, TaskCount, TaskFilters, TaskListItem, TaskStateType, TaskStatistics, UPID,
    VIEW_ID_SCHEMA, remotes::REMOTE_ID_SCHEMA,
};
use proxmox_access_control::CachedUserInfo;
use proxmox_rest_server::WorkerTask;
use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, list_subdirs_api_method,
};
use proxmox_schema::{api, param_bail};
use proxmox_sortable_macro::sortable;

use crate::acl::Access;
use crate::connection::ensure_remote_enabled;
use crate::context::PdmApplication;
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
        description: "Requires Resource.Audit on the guest for its power, migration, configuration \
            and snapshot tasks, or on the node for other tasks. A selected view grants access separately."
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
    #[state] app: PdmApplication,
) -> Result<Vec<TaskListItem>, Error> {
    if vmid.is_some() && remote.is_none() {
        param_bail!(
            "vmid",
            format_err!("requires a remote, as guest IDs are unique only within a remote")
        );
    }

    let audit = task_audit(rpcenv, &app, view.as_deref())?;
    let scope = TaskScope { node, vmid };
    remote_tasks::get_tasks(filters, remote, scope, audit, view).await
}

fn task_audit(
    rpcenv: &dyn RpcEnvironment,
    app: &PdmApplication,
    view: Option<&str>,
) -> Result<Access, Error> {
    let access = Access::new(rpcenv, app)?;
    if let Some(view) = view {
        access.check_audit(&["view", view])?;
    }
    Ok(access)
}

#[api(
    access: {
        permission: &Permission::Anybody,
        description: "Resource.Audit on the guest is needed to list its migration, and on the \
            target remote and node (when known) to include the destination. With a \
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
    #[state] app: PdmApplication,
) -> Result<Vec<RunningMigration>, Error> {
    let audit = task_audit(rpcenv, &app, view.as_deref())?;
    remote_tasks::migrations::running_migrations(view, audit).await
}

#[api(
    access: {
        permission: &Permission::Anybody,
        description: "Counts only tasks visible to the caller or included by the selected view."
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
    #[state] app: PdmApplication,
) -> Result<TaskStatistics, Error> {
    let audit = task_audit(rpcenv, &app, view.as_deref())?;
    let tasks = remote_tasks::get_tasks(filters, remote, TaskScope::default(), audit, view).await?;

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
