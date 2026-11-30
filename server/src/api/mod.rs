//! Common API endpoints

use std::path::Path;
use std::time::Duration;

use anyhow::{Error, bail};
use pdm_api_types::{RemoteUpid, remotes::RemoteType};
use serde_json::{Value, json};

use proxmox_router::{Permission, Router, SubdirMap, list_subdirs_api_method};
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;

pub mod access;
pub mod auto_installer;
pub mod ceph;
pub mod config;
pub mod nodes;
pub mod pbs;
pub mod pve;
pub mod remotes;
pub mod resources;
mod rrd_common;
pub mod sdn;
pub mod subscriptions;

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    ("access", &access::ROUTER),
    ("auto-install", &auto_installer::ROUTER),
    ("ceph", &ceph::ROUTER),
    ("config", &config::ROUTER),
    ("ping", &Router::new().get(&API_METHOD_PING)),
    ("pve", &pve::ROUTER),
    ("pbs", &pbs::ROUTER),
    ("remotes", &remotes::ROUTER),
    ("resources", &resources::ROUTER),
    ("nodes", &nodes::ROUTER),
    ("sdn", &sdn::ROUTER),
    ("subscriptions", &subscriptions::ROUTER),
    ("version", &Router::new().get(&API_METHOD_VERSION)),
]);

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

#[api(
    access: {
        description: "Anyone can access this, just a cheap check if the API daemon is online.",
        permission: &Permission::World,
    },
    returns: {
        type: String,
        description: "The string \"pong\"."
    }
)]
/// A simple ping method. returns "pong"
fn ping() -> Result<String, Error> {
    Ok("pong".to_string())
}

#[api(
    access: {
        description: "Any valid user can access this.",
        permission: &Permission::Anybody,
    },
    returns: {
        type: Object,
        description: "Version information.",
        properties: {
            version: {
                type: String,
                description: "The version string."
            },
            release: {
                type: String,
                description: "The package release.",
            },
            repoid: {
                type: String,
                description: "The repoid."
            },
            "ui-version": {
                type: String,
                optional: true,
                description: "The installed web interface package version.",
            },
        }
    }
)]
/// Return the program's version/release info
fn version() -> Result<Value, Error> {
    let mut info = json!({
        "version": pdm_buildcfg::PROXMOX_PKG_VERSION,
        "release": pdm_buildcfg::PROXMOX_PKG_RELEASE,
        "repoid": pdm_buildcfg::PROXMOX_PKG_REPOID
    });
    if let Some(version) = ui_version() {
        info["ui-version"] = version.into();
    }
    Ok(info)
}

/// The version of the web interface installed alongside the index template.
pub fn ui_version() -> Option<String> {
    let marker =
        std::fs::read_to_string(Path::new(pdm_buildcfg::JS_DIR).join("ui-version")).ok()?;
    let version = marker.trim();
    (!version.is_empty()).then(|| version.to_owned())
}

/// Check a [`RemoteUpid`] matches the expected remote name and type.
pub(crate) fn verify_upid(
    remote: &str,
    remote_type: RemoteType,
    upid: &RemoteUpid,
) -> Result<(), Error> {
    if upid.remote() != remote {
        bail!(
            "remote '{remote}' does not match remote in upid ('{}')",
            upid.remote()
        );
    }
    if upid.remote_type() != remote_type {
        bail!("upid does not belong to a {remote_type} remote");
    }

    Ok(())
}

/// Interval between status requests while waiting for a remote task to finish.
pub(crate) const REMOTE_TASK_POLL_INTERVAL: Duration = Duration::from_secs(1);
