use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use anyhow::Error;
use serde::{Deserialize, Serialize};

use proxmox_sys::fs::CreateOptions;

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(rename_all = "kebab-case")]
/// Metric collection state file content.
struct State {
    remote_status: HashMap<String, RemoteStatus>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "kebab-case")]
pub(super) struct WriteRetry {
    pub since: i64,
    /// Remote time. None once the path no longer holds a cursor back.
    pub retry_from: Option<i64>,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[serde(rename_all = "kebab-case")]
/// A remote's metric collection state.
pub struct RemoteStatus {
    /// Most recent datapoint - time stamp is based on remote time.
    /// For PBS remotes this is the single cursor; for PVE cluster remotes this tracks the overall
    /// maximum and acts as the upgrade fallback before `node_most_recent_datapoint` is populated.
    pub most_recent_datapoint: i64,
    /// Per-node most recent datapoint timestamps for PVE cluster remotes, keyed by node name.
    /// Persisted so a partial scrape omitting one node does not advance that node's cursor past
    /// its uncollected history.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_most_recent_datapoint: BTreeMap<String, i64>,
    /// First observed write failure (PDM time) and retry start for each unwritable RRD.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) write_retries: BTreeMap<String, WriteRetry>,
    /// Last successful metric collection - timestamp based on PDM's time
    pub last_collection: Option<i64>,
    #[serde(skip)]
    /// End of the last metric collection attempt, successful or not - timestamp based on PDM's
    /// time. Not persisted, as it only rate-limits collections for views.
    pub last_attempt: Option<i64>,
    #[serde(skip)]
    /// Per-node deadlines let a returning peer backfill while another node waits for a retry.
    pub backfill_retry_after: BTreeMap<String, tokio::time::Instant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Any error that occurred during the last metric collection attempt.
    pub error: Option<String>,
}

/// Manage and persist metric collection state.
pub struct MetricCollectionState {
    /// Path to the persisted state
    path: PathBuf,
    /// File owner/perms for the persisted state file
    file_options: CreateOptions,
    /// The current state
    state: State,
}

impl MetricCollectionState {
    /// Initialize state by trying to load the existing statefile. If the file does not exist,
    /// state will be empty. If the file  failed to load, state will be empty and
    /// and error will be logged.
    pub fn new(statefile: PathBuf, file_options: CreateOptions) -> Self {
        let state = Self::load_or_default(&statefile)
            .inspect_err(|err| {
                log::error!("could not load metric collection state: {err}");
            })
            .unwrap_or_default();

        Self {
            path: statefile,
            file_options,
            state,
        }
    }

    /// Set a remote's status.
    pub fn set_status(&mut self, remote: String, remote_state: RemoteStatus) {
        self.state.remote_status.insert(remote, remote_state);
    }

    /// Get a remote's status.
    pub fn get_status(&self, remote: &str) -> Option<&RemoteStatus> {
        self.state.remote_status.get(remote)
    }

    /// Persist the state to the statefile.
    pub fn save(&self) -> Result<(), Error> {
        let data = serde_json::to_vec_pretty(&self.state)?;
        proxmox_sys::fs::replace_file(&self.path, &data, self.file_options, true)?;

        Ok(())
    }

    /// Retain all remotes for which the predicate holds.
    pub fn retain(&mut self, check: impl Fn(&str) -> bool) {
        self.state.remote_status.retain(|remote, _| check(remote));
    }

    fn load_or_default(path: &Path) -> Result<State, Error> {
        let content = proxmox_sys::fs::file_read_optional_string(path)?;

        if let Some(content) = content {
            Ok(serde_json::from_str(&content)?)
        } else {
            Ok(Default::default())
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::metric_collection::remote_collection_task::tests::get_create_options;

    use super::*;

    #[test]
    fn round_trips_cluster_and_node_cursors() -> Result<(), Error> {
        let file = tempfile::NamedTempFile::new()?;
        let options = get_create_options();
        let mut state = MetricCollectionState::new(file.path().into(), options);

        state.set_status(
            "some-remote".into(),
            RemoteStatus {
                most_recent_datapoint: 1234,
                node_most_recent_datapoint: BTreeMap::from([
                    ("pve1".into(), 1234),
                    ("pve2".into(), 1200),
                ]),
                ..Default::default()
            },
        );

        state.save()?;

        let state = MetricCollectionState::new(file.path().into(), options);

        let status = state.get_status("some-remote").unwrap();
        assert_eq!(status.most_recent_datapoint, 1234);
        assert_eq!(status.node_most_recent_datapoint.get("pve1"), Some(&1234));
        assert_eq!(status.node_most_recent_datapoint.get("pve2"), Some(&1200));

        Ok(())
    }

    #[test]
    fn loads_legacy_state_without_node_cursors() -> Result<(), Error> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            r#"{"remote-status":{"legacy":{"most-recent-datapoint":5678}}}"#,
        )?;
        let legacy_state = MetricCollectionState::new(file.path().into(), get_create_options());
        let legacy = legacy_state.get_status("legacy").unwrap();
        assert_eq!(legacy.most_recent_datapoint, 5678);
        assert!(legacy.node_most_recent_datapoint.is_empty());

        Ok(())
    }

    #[test]
    fn test_retain() -> Result<(), Error> {
        let file = tempfile::NamedTempFile::new()?;
        let options = get_create_options();
        let mut state = MetricCollectionState::new(file.path().into(), options);

        state.set_status(
            "remote-1".into(),
            RemoteStatus {
                ..Default::default()
            },
        );
        state.set_status(
            "remote-2".into(),
            RemoteStatus {
                ..Default::default()
            },
        );

        state.retain(|remote| remote == "remote-1");

        assert!(state.get_status("remote-1").is_some());
        assert!(state.get_status("remote-2").is_none());

        Ok(())
    }
}
