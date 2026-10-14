//! API types for metric collection.

use serde::{Deserialize, Serialize};

use proxmox_schema::api;

#[api]
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
/// Per-remote collection status.
pub struct RemoteMetricCollectionStatus {
    /// The remote's name.
    pub remote: String,
    /// Any error that occurred during the last collection attempt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Timestamp of last successful collection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_collection: Option<i64>,
}
