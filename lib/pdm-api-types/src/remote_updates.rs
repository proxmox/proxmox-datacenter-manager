use std::collections::HashMap;
use std::ops::{Deref, DerefMut};

use serde::{Deserialize, Serialize};

use proxmox_schema::{ApiType, ObjectSchema, api};

use crate::remotes::RemoteType;

#[api]
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
/// Update summary for all remotes.
pub struct UpdateSummary {
    /// Map containing the update summary each remote.
    pub remotes: RemoteUpdateSummaryWrapper,
}

// This is a hack to allow actual 'maps' (mapping remote name to per-remote data)
// within the realms of our API macro.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct RemoteUpdateSummaryWrapper(HashMap<String, RemoteUpdateSummary>);

impl ApiType for RemoteUpdateSummaryWrapper {
    const API_SCHEMA: proxmox_schema::Schema =
        ObjectSchema::new("Map of per-remote update summaries", &[])
            .additional_properties(true)
            .schema();
}

impl Deref for RemoteUpdateSummaryWrapper {
    type Target = HashMap<String, RemoteUpdateSummary>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for RemoteUpdateSummaryWrapper {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
/// Update summary for a single remote.
pub struct RemoteUpdateSummary {
    /// Map containing the update summary for each node of this remote.
    pub nodes: NodeUpdateSummaryWrapper,
    pub remote_type: RemoteType,
    pub status: RemoteUpdateStatus,
    /// Status message, e.g. the error when the remote could not be polled at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Status for the entire remote.
pub enum RemoteUpdateStatus {
    /// Successfully polled remote.
    Success,
    /// Remote could not be polled.
    Error,
    /// Remote has not been polled yet.
    Unknown,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct NodeUpdateSummaryWrapper(HashMap<String, NodeUpdateSummary>);

impl ApiType for NodeUpdateSummaryWrapper {
    const API_SCHEMA: proxmox_schema::Schema =
        ObjectSchema::new("Map of per-node update summaries", &[])
            .additional_properties(true)
            .schema();
}

impl Deref for NodeUpdateSummaryWrapper {
    type Target = HashMap<String, NodeUpdateSummary>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for NodeUpdateSummaryWrapper {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Status for the entire remote.
pub enum NodeUpdateStatus {
    /// Successfully polled node.
    Success,
    /// Node could not be polled.
    Error,
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Package version information.
pub struct PackageVersion {
    /// Name of the package.
    pub package: String,
    /// Version of the package.
    pub version: String,
}

#[api]
#[derive(Default, Clone, Copy, Debug, Deserialize, Serialize, PartialEq, PartialOrd)]
#[serde(rename_all = "kebab-case")]
/// Product repository status.
pub enum ProductRepositoryStatus {
    // NOTE: These are sorted in ascending severity.
    /// Enterprise repository with a valid subscription.
    Ok,
    /// Non-production-ready (no-subscription, test) repository is enabled.
    NonProductionReady,
    /// Enterprise-repository is enabled, but there is no valid subscription.
    MissingSubscriptionForEnterprise,
    /// No product-specific repository is enabled.
    NoProductRepository,
    /// Other kind of error.
    #[default]
    Error,
}

#[api(
    properties: {
        versions: {
            type: Array,
            optional: true,
            items: {
                type: PackageVersion,
            }
        }
    }
)]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Per-node update summary.
pub struct NodeUpdateSummary {
    /// Kernel comparison, if requested, permitted and both releases are known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<KernelComparison>,
    /// Number of available updates.
    pub number_of_updates: u32,
    /// Unix timestamp of the last refresh.
    pub last_refresh: i64,
    /// Status
    pub status: NodeUpdateStatus,
    /// Status message (e.g. error message)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    /// Unix timestamp of a version-only refresh since the last update check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versions_last_refresh: Option<i64>,
    /// Versions of the most important packages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub versions: Vec<PackageVersion>,
    /// Repository status.
    #[serde(default)]
    pub repository_status: ProductRepositoryStatus,
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Running kernel and newest installed kernel of a node at the last update refresh.
pub struct KernelComparison {
    /// Running kernel release.
    pub running: String,
    /// Newer installed kernel release, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newer: Option<String>,
}

impl NodeUpdateSummary {
    /// Returns the installed product version (`pve-manager` or `proxmox-backup-server`) if
    /// present and non-empty.
    pub fn product_version(&self, remote_type: RemoteType) -> Option<&str> {
        let package = remote_type.product_package();
        self.versions
            .iter()
            .find(|entry| entry.package == package && !entry.version.is_empty())
            .map(|entry| entry.version.as_str())
    }
}

#[api(
    properties: {
        versions: {
            type: Array,
            items: {
                type: NodePackage,
            }
        }
    }
)]
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Versions and installation states of a remote node's important packages.
pub struct NodePackageVersions {
    /// Name of the node.
    pub node: String,
    /// Unix timestamp of when the versions were fetched.
    pub last_refresh: i64,
    /// Release of the running kernel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_kernel: Option<String>,
    /// Version of the running API server, which differs from the installed one until the server
    /// is restarted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_version: Option<String>,
    /// Packages the remote reports, in the order the remote lists them.
    #[serde(default)]
    pub versions: Vec<NodePackage>,
}

impl NodePackageVersions {
    /// Compare kernel image package versions, not release names. Without the running kernel's
    /// package there is no baseline for a comparison.
    pub fn kernel_comparison(&self) -> Option<KernelComparison> {
        let running = self.running_kernel.as_deref()?;
        let mut baseline = None;
        let mut newest = None;
        for package in &self.versions {
            if package.state != PackageState::Installed {
                continue;
            }
            let Some(release) = kernel_release(&package.package) else {
                continue;
            };
            let version = package
                .version
                .as_deref()?
                .parse::<proxmox_deb_version::Version>()
                .ok()?;
            if release == running {
                baseline = Some(version.clone());
            }
            if newest
                .as_ref()
                .is_none_or(|(_, current)| &version > current)
            {
                newest = Some((release, version));
            }
        }
        let (release, version) = newest?;
        let baseline = baseline?;
        Some(KernelComparison {
            running: running.to_string(),
            newer: (version > baseline && release != running).then(|| release.to_string()),
        })
    }
}

/// Kernel image release, excluding meta packages such as `proxmox-kernel-6.17`.
pub fn kernel_release(package: &str) -> Option<&str> {
    let release = package
        .strip_prefix("proxmox-kernel-")
        .or_else(|| package.strip_prefix("pve-kernel-"))?;
    let release = release.strip_suffix("-signed").unwrap_or(release);
    (release.starts_with(|c: char| c.is_ascii_digit()) && release.ends_with("-pve"))
        .then_some(release)
}

#[api]
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
/// Installation state of a package reported by a remote.
pub enum PackageState {
    /// The package is installed and configured.
    Installed,
    /// The package is missing or not fully installed and configured.
    NotCorrectlyInstalled,
    /// Only configuration files remain after removal.
    ResidualConfig,
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// A package reported by a remote.
pub struct NodePackage {
    /// Name of the package.
    pub package: String,
    /// Installed version, if the package is correctly installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Installation state.
    pub state: PackageState,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_comparison() {
        let mut node: NodePackageVersions = serde_json::from_value(serde_json::json!({
            "node": "n1", "last-refresh": 100, "running-kernel": "6.8-2-pve",
            "versions": [
                {"package": "proxmox-kernel-6.8-2-pve", "version": "6.8-2", "state": "installed"},
                {"package": "proxmox-kernel-6.8-10-pve-signed", "version": "6.8-10", "state": "installed"}
            ]
        })).unwrap();
        let comparison = node.kernel_comparison().unwrap();
        let json = serde_json::to_value(&comparison).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"running": "6.8-2-pve", "newer": "6.8-10-pve"})
        );
        assert_eq!(
            serde_json::from_value::<KernelComparison>(json).unwrap(),
            comparison
        );
        node.versions[1].version = Some("invalid:epoch".into());
        assert!(node.kernel_comparison().is_none());
        node.versions.pop();
        assert_eq!(
            serde_json::to_value(node.kernel_comparison().unwrap()).unwrap(),
            serde_json::json!({"running": "6.8-2-pve"})
        );
        node.running_kernel = Some("custom".into());
        assert!(node.kernel_comparison().is_none());
    }

    #[test]
    fn package_without_version_round_trips() {
        let package = NodePackage {
            package: "qemu-server".into(),
            version: None,
            state: PackageState::NotCorrectlyInstalled,
        };
        let value = serde_json::to_value(&package).unwrap();
        assert!(value.get("version").is_none());
        assert_eq!(value["state"], "not-correctly-installed");
        assert_eq!(
            serde_json::from_value::<NodePackage>(value).unwrap(),
            package
        );
    }
}
