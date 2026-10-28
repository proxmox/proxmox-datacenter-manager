use std::sync::LazyLock;

use anyhow::Error;

use pdm_api_types::{NativeUpid, RemoteUpid, TaskFilters, TaskListItem, TaskStateType};
use pve_api_types::PveUpid;

pub mod refresh_task;
pub mod task_cache;

use task_cache::{GetTasks, TaskCache, TaskCacheItem};

use crate::views;

/// Base directory for the remote task cache.
pub const REMOTE_TASKS_DIR: &str = concat!(pdm_buildcfg::PDM_CACHE_DIR_M!(), "/remote-tasks");

/// Maximum size at which the journal will applied early when adding new tasks.
const JOURNAL_MAX_SIZE: u64 = 5 * 1024 * 1024;

/// Rotate once the most recent archive file is at least 24 hour old.
pub const ROTATE_AFTER: u64 = 24 * 3600;

/// Number of uncompressed archive files. These will be be the most recent ones.
const NUMBER_OF_UNCOMPRESSED_FILES: u32 = 2;

/// Get tasks for all remotes
// FIXME: filter for privileges
pub async fn get_tasks(
    filters: TaskFilters,
    remote_filter: Option<String>,
    check_privs: impl Fn(&str) -> bool + Send + 'static,
    view: Option<String>,
) -> Result<Vec<TaskListItem>, Error> {
    let view = views::get_optional_view(view.as_deref())?;

    tokio::task::spawn_blocking(move || {
        let cache = get_cache().read()?;

        let which = match filters.since {
            _ if filters.running => GetTasks::Active,
            Some(since) => GetTasks::Since(since),
            None => GetTasks::All,
        };

        let limit = match filters.limit {
            0 => usize::MAX,
            limit => limit as usize,
        };

        let returned_tasks = cache
            .get_tasks(which)?
            .filter_map(|task| {
                if let Some(remote_filter) = &remote_filter {
                    if task.upid.remote() != remote_filter {
                        return None;
                    }
                }

                match task.upid.native_upid() {
                    Ok(NativeUpid::PveUpid(pve_upid)) => {
                        if let Some(view) = &view {
                            if !view.is_node_included(task.upid.remote(), &pve_upid.node) {
                                return None;
                            }
                        } else if !check_privs(task.upid.remote()) {
                            return None;
                        }
                        Some(TaskListItem {
                            upid: task.upid.to_string(),
                            node: pve_upid.node,
                            pid: pve_upid.pid as i64,
                            pstart: pve_upid.pstart,
                            starttime: pve_upid.starttime,
                            worker_type: pve_upid.worker_type,
                            worker_id: pve_upid.worker_id,
                            user: pve_upid.auth_id,
                            endtime: task.endtime,
                            status: task.status,
                        })
                    }
                    Ok(NativeUpid::PbsUpid(pbs_upid)) => {
                        if let Some(view) = &view {
                            if !view.is_node_included(task.upid.remote(), &pbs_upid.node) {
                                return None;
                            }
                        } else if !check_privs(task.upid.remote()) {
                            return None;
                        }
                        Some(TaskListItem {
                            upid: task.upid.to_string(),
                            node: pbs_upid.node,
                            pid: pbs_upid.pid as i64,
                            pstart: pbs_upid.pstart,
                            starttime: pbs_upid.starttime,
                            worker_type: pbs_upid.worker_type,
                            worker_id: pbs_upid.worker_id,
                            user: pbs_upid.auth_id,
                            endtime: task.endtime,
                            status: task.status,
                        })
                    }
                    Err(err) => {
                        log::error!("could not parse UPID: {err:#}");
                        None
                    }
                }
            })
            .filter(|item| {
                if filters.running && item.endtime.is_some() {
                    return false;
                }

                if let Some(until) = filters.until {
                    if item.starttime > until {
                        return false;
                    }
                }

                if let Some(since) = filters.since {
                    if item.starttime < since {
                        return false;
                    }
                }

                if let Some(needle) = &filters.userfilter {
                    if !item.user.contains(needle) {
                        return false;
                    }
                }

                if let Some(typefilter) = &filters.typefilter {
                    if !item.worker_type.contains(typefilter) {
                        return false;
                    }
                }

                let state = item.status.as_deref().map(TaskStateType::new_from_str);

                match (state, &filters.statusfilter) {
                    (Some(TaskStateType::OK), _) if filters.errors => return false,
                    (Some(state), Some(filters)) => {
                        if !filters.contains(&state) {
                            return false;
                        }
                    }
                    (None, Some(_)) => return false,
                    (None, _) if filters.errors => return false,
                    _ => {}
                }

                true
            })
            .skip(filters.start as usize)
            .take(limit)
            .collect();

        let corrupted = cache.take_corrupted_files();
        drop(cache);

        if !corrupted.is_empty() {
            // If we noticed corrupted archive files while iterating, drop the read lock,
            // acquire the write lock and reset the fetch cutoff so the affected files are
            // repaired on the next fetch cycle.
            if let Err(err) = get_cache()
                .write()
                .and_then(|cache| cache.request_repair(&corrupted))
            {
                log::error!("failed to request repair of corrupted task archive file: {err:#}");
            }
        }

        Ok(returned_tasks)
    })
    .await?
}

/// Insert a newly created PVE task into the list of tracked tasks.
///
/// Any tracked task will be polled with a short interval until the task
/// has finished.
///
/// This function returns the [`RemoteUpid`] of the PVE task even if tracking it fails.
pub async fn track_running_pve_task(remote: String, upid: PveUpid) -> Result<RemoteUpid, Error> {
    let remote_upid: RemoteUpid = (remote, upid.to_string()).try_into()?;
    let task = TaskCacheItem {
        upid: remote_upid.clone(),
        starttime: upid.starttime,
        status: None,
        endtime: None,
    };

    let result = tokio::task::spawn_blocking(move || get_cache().write()?.add_tracked_task(task))
        .await
        .map_err(Error::from)
        .and_then(|result| result);
    if let Err(err) = result {
        log::error!("could not track PVE task {remote_upid}: {err:#}");
    }

    Ok(remote_upid)
}

/// Insert a newly created PBS task into the list of tracked tasks.
///
/// Any tracked task will be polled with a short interval until the task
/// has finished.
///
/// This function returns the [`RemoteUpid`] of the tracked PBS task.
pub async fn track_running_pbs_task(
    remote: String,
    upid: pbs_api_types::UPID,
) -> Result<RemoteUpid, Error> {
    tokio::task::spawn_blocking(move || {
        let remote_upid: RemoteUpid = (remote, upid.to_string()).try_into()?;
        let cache = get_cache().write()?;

        let task = TaskCacheItem {
            upid: remote_upid.clone(),
            starttime: upid.starttime,
            status: None,
            endtime: None,
        };
        cache.add_tracked_task(task)?;

        Ok(remote_upid)
    })
    .await?
}

/// Forget the task fetch state and the running tasks of a removed remote.
pub async fn remove_remote(remote: String) -> Result<(), Error> {
    tokio::task::spawn_blocking(move || get_cache().write()?.remove_remote(&remote)).await?
}

/// Get a reference to the [`TaskCache`] instance.
pub fn get_cache() -> &'static TaskCache {
    static CACHE: LazyLock<TaskCache> = LazyLock::new(|| {
        let file_options = proxmox_product_config::default_create_options();

        TaskCache::new(
            REMOTE_TASKS_DIR,
            file_options,
            NUMBER_OF_UNCOMPRESSED_FILES,
            ROTATE_AFTER,
            JOURNAL_MAX_SIZE,
        )
    });

    &CACHE
}

/// Get the number of days for which the history of remote tasks is kept, from the node config.
///
/// As an archive file is started every [`ROTATE_AFTER`] seconds, this is also the number of archive
/// files to keep.
pub fn history_days() -> Result<u32, Error> {
    let (config, _) = pdm_config::node::config()?;
    Ok(config.remote_task_max_days())
}
