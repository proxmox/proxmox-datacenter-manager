//! Common API crate for PDM.

#![deny(clippy::disallowed_methods)]

pub mod acl;
pub mod api;
pub mod api_cache;
pub mod auth;
pub mod ceph;
pub mod context;
pub mod env;
pub mod jobstate;
pub mod location_cache;
pub mod metric_collection;
pub mod namespaced_cache;
pub mod parallel_fetcher;
pub mod remote_cache;
pub mod remote_tasks;
pub mod remote_updates;
pub mod report;
pub mod resource_cache;
pub mod task_utils;
pub mod views;

pub mod connection;
pub mod pbs_client;
pub mod remote_error;
pub mod sdn_client;

#[cfg(any(remote_config = "faked", test))]
pub mod test_support;

use anyhow::Error;
use serde_json::{Value, json};

pub(crate) async fn send_api_command(command: &Value) -> Result<(), Error> {
    let pid = proxmox_rest_server::read_pid(pdm_buildcfg::PDM_API_PID_FN)?;
    let socket = proxmox_daemon::command_socket::path_from_pid(pid);
    proxmox_daemon::command_socket::send(socket, command).await?;
    Ok(())
}

pub(crate) async fn reload_api_certificate() -> Result<(), Error> {
    send_api_command(&json!({ "command": "reload-certificate" })).await
}
