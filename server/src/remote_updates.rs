use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::{Error, bail};
use futures::{StreamExt, stream};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Semaphore};
use tokio::time::{Instant, timeout_at};

use proxmox_apt_api_types::{APTRepositoriesResult, APTStandardRepoSummary, APTUpdateInfo};
use proxmox_apt_history::{HistoryEntry, HistoryListOptions, TermLogFormat, TransactionChangelog};
use proxmox_deb_changelog::ChangelogEntry;
use proxmox_router::http_err;
use proxmox_section_config::typed::SectionConfigData;

use pdm_api_types::RemoteUpid;
use pdm_api_types::remote_updates::{
    NodePackage, NodePackageVersions, NodeUpdateStatus, NodeUpdateSummary,
    NodeUpdateSummaryWrapper, PackageState, PackageVersion, ProductRepositoryStatus,
    RemoteUpdateStatus, RemoteUpdateSummary, UpdateSummary,
};
use pdm_api_types::remotes::{Remote, RemoteType};
use pve_api_types::GetAptTermLogFormat;

use crate::namespaced_cache::CacheError;
use crate::parallel_fetcher::{
    DEFAULT_MAX_CONNECTIONS, DEFAULT_MAX_CONNECTIONS_PER_REMOTE, ParallelFetcher,
};
use crate::{api_cache, connection, context, remote_error};

const OLD_CACHEFILE: &str = concat!(pdm_buildcfg::PDM_CACHE_DIR_M!(), "/remote-updates.json");

const UPDATE_SUMMARY_CACHE_KEY: &str = "remote-updates";

/// Key of the full package version lists in the namespace of each remote.
///
/// These are kept out of the global update summary, which is polled frequently and only needs the
/// product version of each node.
const PACKAGE_VERSIONS_CACHE_KEY: &str = "package-versions";

#[derive(Clone, Default, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
struct NodeUpdateInfo {
    updates: Vec<APTUpdateInfo>,
    last_refresh: i64,
    versions: Vec<PackageVersion>,
    repository_status: ProductRepositoryStatus,
    #[serde(default)]
    package_versions: NodePackageVersions,
}

impl From<&NodeUpdateInfo> for NodeUpdateSummary {
    fn from(value: &NodeUpdateInfo) -> Self {
        Self {
            kernel: None,
            number_of_updates: value.updates.len() as u32,
            last_refresh: value.last_refresh,
            versions_last_refresh: None,
            status: NodeUpdateStatus::Success,
            status_message: None,
            versions: value.versions.clone(),
            repository_status: value.repository_status,
        }
    }
}

/// Build a [`NodeUpdateSummary`] describing a failed fetch for a single node.
fn node_error_summary(err: &Error) -> NodeUpdateSummary {
    NodeUpdateSummary {
        kernel: None,
        number_of_updates: 0,
        last_refresh: 0,
        versions_last_refresh: None,
        status: NodeUpdateStatus::Error,
        status_message: Some(remote_error::describe_error(err)),
        versions: Vec::new(),
        repository_status: ProductRepositoryStatus::Error,
    }
}

/// Return a list of available updates for a given remote node.
pub async fn list_available_updates(
    remote: Remote,
    node: String,
) -> Result<Vec<APTUpdateInfo>, Error> {
    // Cache entries are keyed by the node names a full refresh uses. PBS has a single node, which
    // the refresh calls "localhost", whatever name the request used. On PVE, "localhost" is the
    // node the request happened to reach, so its result cannot be cached under a node name.
    let node = match remote.ty {
        RemoteType::Pbs => "localhost".to_string(),
        RemoteType::Pve => node,
    };
    let updates = fetch_available_updates((), remote.clone(), node.clone()).await?;
    if remote.ty == RemoteType::Pve && node == "localhost" {
        return Ok(updates.updates);
    }

    let summary = NodeUpdateSummary::from(&updates);
    let package_versions = updates.package_versions.clone();
    let fetched = summary.last_refresh;

    // Update cache entry asynchronously, no need to wait for it.
    tokio::task::spawn(async move {
        if let Err(err) = update_cached_versions_for_node(&remote, package_versions).await {
            log::error!("could not update '{PACKAGE_VERSIONS_CACHE_KEY}' API cache entry: {err}");
        }
        if let Err(err) = update_cached_summary_for_node(remote, node, summary, fetched).await {
            log::error!("could not update 'remote-updates' API cache entry: {err}");
        }
    });

    Ok(updates.updates)
}

/// Trigger `apt update` on a remote node.
///
/// The function returns a `[RemoteUpid]` for the started update task.
pub async fn update_apt_database(remote: &Remote, node: &str) -> Result<RemoteUpid, Error> {
    match remote.ty {
        RemoteType::Pve => {
            let client = connection::make_pve_client(remote)?;

            let params = pve_api_types::AptUpdateParams {
                notify: Some(false),
                quiet: Some(false),
            };
            let upid = client.update_apt_database(node, params).await?;

            crate::api::pve::new_remote_upid(remote.id.clone(), upid).await
        }
        RemoteType::Pbs => {
            let client = connection::make_pbs_client(remote)?;

            let params = crate::pbs_client::AptUpdateParams {
                notify: Some(false),
                quiet: Some(false),
            };
            let upid = client.update_apt_database(params).await?;

            crate::api::pbs::new_remote_upid(remote.id.clone(), upid).await
        }
    }
}

/// Get the changelog for a given package.
pub async fn get_changelog(remote: &Remote, node: &str, package: String) -> Result<String, Error> {
    match remote.ty {
        RemoteType::Pve => {
            let client = connection::make_pve_client(remote)?;

            client
                .get_package_changelog(node, package, None)
                .await
                .map_err(Into::into)
        }
        RemoteType::Pbs => {
            let client = connection::make_pbs_client(remote)?;

            client
                .get_package_changelog(package, None)
                .await
                .map_err(Into::into)
        }
    }
}

/// Get the changelog entries for the pending updates of a remote node, grouped by source package.
pub async fn get_update_changelogs(
    remote: &Remote,
    node: &str,
) -> Result<Vec<TransactionChangelog>, Error> {
    let result = match remote.ty {
        RemoteType::Pve => {
            let client = connection::make_pve_client(remote)?;
            client.get_update_changelogs(node).await
        }
        RemoteType::Pbs => {
            let client = connection::make_pbs_client(remote)?;
            client.get_update_changelogs().await
        }
    };

    result.map_err(|err| {
        remote_apt_error(
            err,
            "The node runs a version that cannot list the changelogs of all pending updates. \
            Select a package and press Changelog to see its changes.",
        )
    })
}

const NO_HISTORY: &str = "The node runs a version that does not provide the update history.";

/// List the APT transactions of a remote node, newest first.
pub async fn list_history(
    remote: &Remote,
    node: &str,
    options: HistoryListOptions,
) -> Result<Vec<HistoryEntry>, Error> {
    let result = match remote.ty {
        RemoteType::Pve => {
            let client = connection::make_pve_client(remote)?;
            client
                .list_apt_history(
                    node,
                    options.limit,
                    options.package,
                    options.since,
                    options.until,
                )
                .await
        }
        RemoteType::Pbs => {
            let client = connection::make_pbs_client(remote)?;
            client.list_apt_history(&options).await
        }
    };
    result.map_err(|err| remote_apt_error(err, NO_HISTORY))
}

/// Get the terminal output of an APT transaction of a remote node.
pub async fn get_term_log(
    remote: &Remote,
    node: &str,
    start_time: i64,
    start_index: Option<u32>,
    format: Option<TermLogFormat>,
) -> Result<String, Error> {
    let result = match remote.ty {
        RemoteType::Pve => {
            let client = connection::make_pve_client(remote)?;
            let format = format.map(|format| match format {
                TermLogFormat::Plain => GetAptTermLogFormat::Plain,
                TermLogFormat::Styled => GetAptTermLogFormat::Styled,
            });
            client
                .get_apt_term_log(node, format, start_index, start_time)
                .await
        }
        RemoteType::Pbs => {
            let client = connection::make_pbs_client(remote)?;
            let format = format.map(|format| match format {
                TermLogFormat::Plain => "plain",
                TermLogFormat::Styled => "styled",
            });
            client
                .get_apt_term_log(start_time, start_index, format)
                .await
        }
    };
    result.map_err(|err| remote_apt_error(err, NO_HISTORY))
}

/// Get the changelog entries for the package changes of an APT transaction of a remote node.
pub async fn get_transaction_changelogs(
    remote: &Remote,
    node: &str,
    start_time: i64,
    start_index: Option<u32>,
) -> Result<Vec<TransactionChangelog>, Error> {
    let result = match remote.ty {
        RemoteType::Pve => {
            let client = connection::make_pve_client(remote)?;
            client
                .get_transaction_changelogs(node, start_index, start_time)
                .await
        }
        RemoteType::Pbs => {
            let client = connection::make_pbs_client(remote)?;
            client
                .get_transaction_changelogs(start_time, start_index)
                .await
        }
    };
    result.map_err(|err| remote_apt_error(err, NO_HISTORY))
}

/// Get the changelog of a package installed on a remote node, optionally limited to a version
/// range.
pub async fn get_installed_changelog(
    remote: &Remote,
    node: &str,
    name: String,
    since_version: Option<String>,
    to_version: Option<String>,
) -> Result<Vec<ChangelogEntry>, Error> {
    let result = match remote.ty {
        RemoteType::Pve => {
            let client = connection::make_pve_client(remote)?;
            client
                .get_installed_changelog(node, name, since_version, to_version)
                .await
        }
        RemoteType::Pbs => {
            let client = connection::make_pbs_client(remote)?;
            client
                .get_installed_changelog(&name, since_version.as_deref(), to_version.as_deref())
                .await
        }
    };
    result.map_err(|err| remote_apt_error(err, NO_HISTORY))
}

/// Explains with `missing` that the remote runs a version without the requested endpoint, which
/// PVE answers with 501 and PBS with 404 for the unknown path. Other errors keep a 404 status, as
/// clients tell missing changelogs or transactions apart by it.
fn remote_apt_error(err: proxmox_client::Error, missing: &str) -> Error {
    match err {
        proxmox_client::Error::Api(StatusCode::NOT_IMPLEMENTED, _) => {
            http_err!(NOT_IMPLEMENTED, "{missing}")
        }
        proxmox_client::Error::Api(StatusCode::NOT_FOUND, message) => {
            if message.starts_with("Path '") {
                http_err!(NOT_IMPLEMENTED, "{missing}")
            } else {
                http_err!(NOT_FOUND, "{message}")
            }
        }
        err => crate::remote_error::into_http_error(err),
    }
}

/// Get update summary for all managed remotes.
pub async fn get_available_updates_summary() -> Result<UpdateSummary, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;

    let cache_content = get_cached_summary_or_default().await?;

    let mut summary = UpdateSummary::default();

    for (remote_name, remote) in &config {
        if remote.is_disabled() {
            continue;
        }
        match cache_content.remotes.get(remote_name) {
            Some(remote_summary) => {
                summary
                    .remotes
                    .insert(remote_name.into(), remote_summary.clone());
            }
            None => {
                summary.remotes.insert(
                    remote_name.into(),
                    RemoteUpdateSummary {
                        nodes: NodeUpdateSummaryWrapper::default(),
                        remote_type: remote.ty,
                        status: RemoteUpdateStatus::Unknown,
                        status_message: None,
                    },
                );
            }
        }
    }

    Ok(summary)
}

/// Return cached update information from specific remote
pub async fn get_available_updates_for_remote(remote: &str) -> Result<RemoteUpdateSummary, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;

    if let Some(remote) = config.get(remote) {
        connection::ensure_remote_enabled(remote)?;
        let cache_content = get_cached_summary_or_default().await?;
        Ok(cache_content
            .remotes
            .get(&remote.id)
            .cloned()
            .unwrap_or_else(|| RemoteUpdateSummary {
                nodes: NodeUpdateSummaryWrapper::default(),
                remote_type: remote.ty,
                status: RemoteUpdateStatus::Unknown,
                status_message: None,
            }))
    } else {
        bail!("no such remote '{remote}'");
    }
}

/// Turn a cache-read result into a summary, falling back to the default on any error.
///
/// This ensures that the cache self-heals if an entry got corrupted for some reason,
/// instead of leaving the surrounding code path stuck on a read error it has no way to
/// recover from.
fn summary_or_default(result: Result<Option<UpdateSummary>, CacheError>) -> UpdateSummary {
    result
        .inspect_err(|err| {
            log::error!("could not read 'remote-updates' entry from API cache: {err}")
        })
        .unwrap_or_default()
        .unwrap_or_default()
}

/// Read the cached summary from the API cache, or return a default, empty summary.
async fn get_cached_summary_or_default() -> Result<UpdateSummary, Error> {
    let guard = api_cache::read_global().await?;
    let summary = summary_or_default(guard.get::<UpdateSummary>(UPDATE_SUMMARY_CACHE_KEY).await);
    Ok(summary)
}

/// Drop the cached update summary of a removed remote, which a new remote with the same ID would
/// otherwise show until the next refresh.
pub async fn forget_remote(remote: &str) -> Result<(), Error> {
    let cache = api_cache::write_global().await?;
    let mut summary =
        summary_or_default(cache.get::<UpdateSummary>(UPDATE_SUMMARY_CACHE_KEY).await);
    if summary.remotes.remove(remote).is_some() {
        cache.set(UPDATE_SUMMARY_CACHE_KEY, summary).await?;
    }
    Ok(())
}

/// Whether a stored entry is newer than an incoming one for the same node and has to be kept.
///
/// A fetch that finishes late, like a slow full refresh, must not replace what a later fetch
/// stored. A stored timestamp in the future predates a backwards clock step and cannot be
/// compared, so it is replaced, instead of blocking updates until the clock catches up.
fn keep_stored_entry(stored: i64, incoming: i64, now: i64) -> bool {
    stored > incoming && stored <= now
}

fn merge_node_summary(
    nodes: &mut NodeUpdateSummaryWrapper,
    node: String,
    mut summary: NodeUpdateSummary,
    fetched: i64,
    now: i64,
) {
    if let Some(stored) = nodes.get(&node) {
        if keep_stored_entry(stored.last_refresh, fetched, now) {
            return;
        }
        if stored
            .versions_last_refresh
            .is_some_and(|version_time| keep_stored_entry(version_time, fetched, now))
        {
            summary.versions.clone_from(&stored.versions);
            summary.versions_last_refresh = stored.versions_last_refresh;
        }
    }
    nodes.insert(node, summary);
}

async fn update_cached_summary_for_node(
    remote: Remote,
    node: String,
    node_data: NodeUpdateSummary,
    fetched: i64,
) -> Result<(), Error> {
    let cache = api_cache::write_global().await?;
    if !still_configured(&remote).await? {
        return Ok(());
    }
    let mut cache_content =
        summary_or_default(cache.get::<UpdateSummary>(UPDATE_SUMMARY_CACHE_KEY).await);

    let remote_entry =
        cache_content
            .remotes
            .entry(remote.id)
            .or_insert_with(|| RemoteUpdateSummary {
                nodes: Default::default(),
                remote_type: remote.ty,
                status: RemoteUpdateStatus::Success,
                status_message: None,
            });

    merge_node_summary(
        &mut remote_entry.nodes,
        node,
        node_data,
        fetched,
        proxmox_time::epoch_i64(),
    );
    cache.set(UPDATE_SUMMARY_CACHE_KEY, cache_content).await?;

    Ok(())
}

/// Return the cached package versions of all nodes of a remote, sorted by node name.
///
/// The versions of a node are kept while it cannot be reached, so they reflect the last successful
/// refresh, see [`NodePackageVersions::last_refresh`].
pub async fn get_package_versions_for_remote(
    remote: &str,
) -> Result<Vec<NodePackageVersions>, Error> {
    let cache = api_cache::read_remote(remote).await?;
    let mut versions = cache
        .get::<Vec<NodePackageVersions>>(PACKAGE_VERSIONS_CACHE_KEY)
        .await
        .inspect_err(|err| {
            log::error!("could not read '{PACKAGE_VERSIONS_CACHE_KEY}' entry from API cache: {err}")
        })
        .unwrap_or_default()
        .unwrap_or_default();

    versions.sort_by(|a, b| a.node.cmp(&b.node));

    Ok(versions)
}

async fn update_cached_versions_for_node(
    remote: &Remote,
    node_versions: NodePackageVersions,
) -> Result<(), Error> {
    let cache = api_cache::write_remote(&remote.id).await?;
    if !still_configured(remote).await? {
        return Ok(());
    }
    let mut versions = cache
        .get::<Vec<NodePackageVersions>>(PACKAGE_VERSIONS_CACHE_KEY)
        .await
        .unwrap_or_default()
        .unwrap_or_default();

    let now = proxmox_time::epoch_i64();
    if versions.iter().any(|entry| {
        entry.node == node_versions.node
            && keep_stored_entry(entry.last_refresh, node_versions.last_refresh, now)
    }) {
        return Ok(());
    }

    versions.retain(|entry| entry.node != node_versions.node);
    versions.push(node_versions);
    cache.set(PACKAGE_VERSIONS_CACHE_KEY, versions).await?;

    Ok(())
}

/// Drop the cached package versions of a remote, for example when it was removed or replaced while
/// a refresh was running.
///
/// This is best effort, failures are only logged.
async fn invalidate_package_versions_for_remote(remote: &str) {
    let cache = match api_cache::write_remote(remote).await {
        Ok(cache) => cache,
        Err(err) => {
            log::error!("could not open API cache for {remote}: {err}");
            return;
        }
    };
    if let Err(err) = cache.remove(PACKAGE_VERSIONS_CACHE_KEY).await {
        log::error!(
            "could not remove '{PACKAGE_VERSIONS_CACHE_KEY}' cache entry of {remote}: {err}"
        );
    }
}

/// Keep entries fetched since the refresh began, even if its older node list omits them.
fn retain_current_node_versions(
    versions: &mut Vec<NodePackageVersions>,
    nodes: &[String],
    started: i64,
) {
    versions.retain(|entry| nodes.contains(&entry.node) || entry.last_refresh >= started);
}

/// Drop older cached package versions of nodes which are no longer part of the remote.
async fn prune_cached_versions(remote: &str, nodes: &[String], started: i64) -> Result<(), Error> {
    let cache = api_cache::write_remote(remote).await?;
    let Some(mut versions) = cache
        .get::<Vec<NodePackageVersions>>(PACKAGE_VERSIONS_CACHE_KEY)
        .await
        .unwrap_or_default()
    else {
        return Ok(());
    };

    let count = versions.len();
    retain_current_node_versions(&mut versions, nodes, started);
    if versions.len() != count {
        cache.set(PACKAGE_VERSIONS_CACHE_KEY, versions).await?;
    }

    Ok(())
}

/// Refresh the remote update cache.
///
/// Each node's result is cached as it arrives, so one slow or unreachable node or remote only
/// delays its own entry. The final pass records whole-remote failures and prunes vanished
/// remotes and nodes.
pub async fn refresh_update_summary_cache(remotes: Vec<Remote>) -> Result<(), Error> {
    let refresh_started = proxmox_time::epoch_i64();
    let queried: HashMap<String, Remote> = remotes
        .iter()
        .map(|remote| (remote.id.clone(), remote.clone()))
        .collect();
    let fetcher = ParallelFetcher::new(context::pdm_application(), ());

    let fetch_response = fetcher
        .do_for_all_remote_nodes(remotes.into_iter(), |args| async move {
            let node_started = proxmox_time::epoch_i64();
            let result =
                fetch_available_updates((), args.remote().clone(), args.node().to_string()).await;

            let (summary, fetched) = match &result {
                Ok(update_info) => (update_info.into(), update_info.last_refresh),
                Err(err) => (node_error_summary(err), node_started),
            };
            if let Ok(update_info) = &result {
                if let Err(err) = update_cached_versions_for_node(
                    args.remote(),
                    update_info.package_versions.clone(),
                )
                .await
                {
                    log::error!(
                        "could not update '{PACKAGE_VERSIONS_CACHE_KEY}' API cache entry: {err}"
                    );
                }
            }
            if let Err(err) = update_cached_summary_for_node(
                args.remote().clone(),
                args.node().to_string(),
                summary,
                fetched,
            )
            .await
            {
                log::error!("could not update 'remote-updates' API cache entry: {err}");
            }

            result
        })
        .await;

    let cache = api_cache::write_global().await?;
    let (config, _digest) = tokio::task::spawn_blocking(pdm_config::remotes::config).await??;
    let mut content =
        summary_or_default(cache.get::<UpdateSummary>(UPDATE_SUMMARY_CACHE_KEY).await);

    // The current nodes of each remote whose node list could be fetched.
    let mut remote_nodes = Vec::new();

    let now = proxmox_time::epoch_i64();
    for remote_response in fetch_response {
        let remote_name = remote_response.remote().to_string();

        let entry = content
            .remotes
            .entry(remote_name.clone())
            .or_insert_with(|| RemoteUpdateSummary {
                nodes: Default::default(),
                remote_type: remote_response.remote_type(),
                status: RemoteUpdateStatus::Success,
                status_message: None,
            });

        match remote_response.nodes() {
            Ok(node_responses) => {
                // A node missing from this topology may have joined during a newer refresh.
                entry.nodes.retain(|name, stored| {
                    stored.last_refresh >= refresh_started
                        || node_responses.iter().any(|n| n.node_name() == name)
                });
                remote_nodes.push((
                    remote_name.clone(),
                    node_responses
                        .iter()
                        .map(|n| n.node_name().to_string())
                        .collect::<Vec<_>>(),
                ));

                entry.status = RemoteUpdateStatus::Success;
                entry.status_message = None;

                for node_response in node_responses {
                    let node_name = node_response.node_name().to_string();

                    // A failed fetch has no time of its own, the start of the refresh bounds it.
                    let (summary, fetched): (NodeUpdateSummary, i64) = match node_response.data() {
                        Ok(update_info) => (update_info.into(), update_info.last_refresh),
                        Err(err) => {
                            log::error!(
                                "could not fetch available updates from node '{node_name}': {}",
                                remote_error::describe_error(err)
                            );
                            (node_error_summary(err), refresh_started)
                        }
                    };

                    // Each node's result was stored as it arrived already. Listing the updates of
                    // the node may have stored a newer one since, which is kept.
                    merge_node_summary(&mut entry.nodes, node_name, summary, fetched, now);
                }
            }
            Err(err) => {
                entry.status = RemoteUpdateStatus::Error;
                let err = remote_error::describe_error(err);
                log::error!("could not fetch available updates from remote '{remote_name}': {err}");
                entry.status_message = Some(err);
                entry.nodes.clear();
            }
        }
    }

    // Only prune remotes that are gone from the config: a refresh may cover just the subset of
    // remotes the caller may modify, and remotes may have been removed while it ran.
    let mut removed_remotes = HashSet::new();
    content.remotes.retain(|remote, _| {
        let keep = keep_summary(&config, &queried, remote);
        if !keep {
            removed_remotes.insert(remote.clone());
        }
        keep
    });

    cache.set(UPDATE_SUMMARY_CACHE_KEY, content).await?;
    drop(cache);

    for remote in &removed_remotes {
        invalidate_package_versions_for_remote(remote).await;
    }

    for (remote, nodes) in remote_nodes {
        if removed_remotes.contains(&remote) {
            continue;
        }
        if let Err(err) = prune_cached_versions(&remote, &nodes, refresh_started).await {
            log::error!("could not prune '{PACKAGE_VERSIONS_CACHE_KEY}' API cache entry: {err}");
        }
    }

    cleanup_old_cachefile().await?;

    Ok(())
}

/// Whether to keep the cached summary of `remote` after a refresh that queried the remotes in
/// `queried`: if it is still configured, and with the endpoints the refresh queried. A remote that
/// was removed and added again with other endpoints while the refresh ran would otherwise show the
/// updates of the old ones until the next refresh.
fn keep_summary(
    config: &SectionConfigData<Remote>,
    queried: &HashMap<String, Remote>,
    remote: &str,
) -> bool {
    match (config.get(remote), queried.get(remote)) {
        (None, _) => false,
        (Some(configured), Some(queried)) => same_remote(configured, queried),
        (Some(_), None) => true,
    }
}

/// Whether two entries of a remote are of the same type and have the same endpoints, so that data
/// fetched with one applies to the other.
pub(crate) fn same_remote(a: &Remote, b: &Remote) -> bool {
    fn hostnames(remote: &Remote) -> HashSet<&str> {
        remote
            .nodes
            .iter()
            .map(|node| node.hostname.as_str())
            .collect()
    }
    a.ty == b.ty && hostnames(a) == hostnames(b)
}

/// Whether `remote` is still configured with the endpoints it was fetched from.
///
/// Writers check this while they hold the lock of the cache namespace they write to: removing a
/// remote saves the config before it clears that namespace, so its data cannot come back.
async fn still_configured(remote: &Remote) -> Result<bool, Error> {
    let (config, _) = tokio::task::spawn_blocking(pdm_config::remotes::config).await??;
    Ok(config
        .get(&remote.id)
        .is_some_and(|configured| same_remote(configured, remote)))
}

// FIXME: We can remove this pretty soon.
async fn cleanup_old_cachefile() -> Result<(), Error> {
    tokio::task::spawn_blocking(|| {
        if let Err(err) = std::fs::remove_file(OLD_CACHEFILE) {
            if err.kind() != std::io::ErrorKind::NotFound {
                log::error!(
                    "could not clean up old remote update cache file {OLD_CACHEFILE}: {err}"
                );
            }
        } else {
            log::info!("removed obsolete remote update cachefile {OLD_CACHEFILE}")
        }
    })
    .await?;

    Ok(())
}

async fn fetch_available_updates(
    _context: (),
    remote: Remote,
    node: String,
) -> Result<NodeUpdateInfo, Error> {
    match remote.ty {
        RemoteType::Pve => {
            let client = connection::make_pve_client(&remote)?;

            let updates = client
                .list_available_updates(&node)
                .await?
                .into_iter()
                .map(map_pve_update_info)
                .collect();

            let package_versions =
                map_pve_package_versions(node.clone(), client.get_package_versions(&node).await?);
            let versions = product_version(&package_versions, remote.ty.product_package());

            let repos = client.get_apt_repositories(&node).await?;
            let subscription_info = client.get_subscription(&node).await?;

            let has_active_subscription =
                subscription_info.status == pve_api_types::NodeSubscriptionInfoStatus::Active;

            let repository_status = check_repository_status(&repos, has_active_subscription);

            Ok(NodeUpdateInfo {
                last_refresh: package_versions.last_refresh,
                updates,
                versions,
                repository_status,
                package_versions,
            })
        }
        RemoteType::Pbs => {
            let client = connection::make_pbs_client(&remote)?;
            let updates = client.list_available_updates().await?;

            let package_versions =
                map_pbs_package_versions(node.clone(), client.get_package_versions().await?);
            let versions = product_version(&package_versions, remote.ty.product_package());

            let repos = client.get_apt_repositories().await?;
            let subscription_info = client.get_subscription().await?;

            let has_active_subscription =
                subscription_info.status == proxmox_subscription::SubscriptionStatus::Active;

            let repository_status = check_repository_status(&repos, has_active_subscription);

            Ok(NodeUpdateInfo {
                last_refresh: package_versions.last_refresh,
                updates,
                versions,
                repository_status,
                package_versions,
            })
        }
    }
}

fn map_pve_update_info(info: pve_api_types::AptUpdateInfo) -> APTUpdateInfo {
    APTUpdateInfo {
        package: info.package,
        title: info.title,
        arch: info.arch.to_string(),
        description: info.description,
        version: info.version,
        old_version: info.old_version,
        origin: info.origin,
        priority: info.priority,
        section: info.section,
        extra_info: None,
    }
}

const VERSION_WAIT: Duration = Duration::from_secs(5);
const VERSION_MAX_AGE: i64 = 60;

// Only explicit version refreshes share this lock. Cached status reads and full update checks do
// not wait for remote I/O. A second tab checks freshness after the first publishes its results.
static VERSION_REFRESH: Mutex<()> = Mutex::const_new(());

fn version_is_recent(node: &NodeUpdateSummary, now: i64) -> bool {
    [Some(node.last_refresh), node.versions_last_refresh]
        .into_iter()
        .flatten()
        .any(|time| time > 0 && (0..VERSION_MAX_AGE).contains(&now.saturating_sub(time)))
}

fn store_product_version(
    node: &mut NodeUpdateSummary,
    ty: RemoteType,
    version: Option<String>,
    fetched: i64,
    now: i64,
) -> bool {
    if keep_stored_entry(node.last_refresh, fetched, now)
        || node
            .versions_last_refresh
            .is_some_and(|time| keep_stored_entry(time, fetched, now))
    {
        return false;
    }
    let package = ty.product_package();
    node.versions.retain(|entry| entry.package != package);
    if let Some(version) = version {
        node.versions.push(PackageVersion {
            package: package.into(),
            version,
        });
    }
    node.versions_last_refresh = Some(fetched);
    true
}

/// Refresh just the installed versions of known nodes on the caller's remotes. One deadline for
/// the batch lets us publish the answers already received without waiting on the slowest remote.
pub(crate) async fn refresh_product_versions(remotes: &[Remote]) -> Result<(), Error> {
    let deadline = Instant::now() + VERSION_WAIT;
    let Ok(_guard) = timeout_at(deadline, VERSION_REFRESH.lock()).await else {
        return Ok(());
    };
    let cached = get_cached_summary_or_default().await?;
    let fetched = proxmox_time::epoch_i64();
    let slots = &Semaphore::new(DEFAULT_MAX_CONNECTIONS);
    let mut probes = stream::SelectAll::new();
    for remote in remotes {
        let Some(summary) = cached
            .remotes
            .get(&remote.id)
            .filter(|entry| entry.remote_type == remote.ty)
        else {
            continue;
        };
        let nodes: Vec<_> = summary
            .nodes
            .iter()
            .filter(|(_, node)| !version_is_recent(node, fetched))
            .map(|(name, _)| name.clone())
            .collect();
        probes.push(
            stream::iter(nodes)
                .map(move |node| async move {
                    let _permit = slots.acquire().await.unwrap();
                    let version = installed_product_version(remote, &node).await;
                    (remote, node, version)
                })
                .buffer_unordered(DEFAULT_MAX_CONNECTIONS_PER_REMOTE),
        );
    }
    let mut results = Vec::new();
    while let Ok(Some((remote, node, version))) = timeout_at(deadline, probes.next()).await {
        match version {
            Ok(version) => results.push((remote, node, version)),
            Err(err) => log::debug!(
                "could not query version of '{node}' on '{}': {err}",
                remote.id
            ),
        }
    }
    drop(probes);
    if results.is_empty() {
        return Ok(());
    }

    let cache = api_cache::write_global().await?;
    let (config, _) = pdm_config::remotes::config()?;
    let Some(mut summary) = cache.get::<UpdateSummary>(UPDATE_SUMMARY_CACHE_KEY).await? else {
        return Ok(());
    };
    let mut changed = false;
    let now = proxmox_time::epoch_i64();
    for (remote, name, version) in results {
        if !config
            .get(&remote.id)
            .is_some_and(|configured| !configured.is_disabled() && same_remote(configured, remote))
        {
            continue;
        }
        if let Some(node) = summary
            .remotes
            .get_mut(&remote.id)
            .filter(|entry| entry.remote_type == remote.ty)
            .and_then(|entry| entry.nodes.get_mut(&name))
        {
            changed |= store_product_version(node, remote.ty, version, fetched, now);
        }
    }
    if changed {
        cache.set(UPDATE_SUMMARY_CACHE_KEY, summary).await?;
    }
    Ok(())
}

/// Read just the installed versions, without refreshing the node's update or repository status.
async fn installed_product_version(remote: &Remote, node: &str) -> Result<Option<String>, Error> {
    let versions = match remote.ty {
        RemoteType::Pve => {
            let packages = connection::make_pve_client(remote)?
                .get_package_versions(node)
                .await?;
            map_pve_package_versions(node.into(), packages)
        }
        RemoteType::Pbs => {
            let packages = connection::make_pbs_client(remote)?
                .get_package_versions()
                .await?;
            map_pbs_package_versions(node.into(), packages)
        }
    };
    Ok(product_version(&versions, remote.ty.product_package())
        .into_iter()
        .next()
        .map(|v| v.version)
        .filter(|v| !v.is_empty()))
}

/// The version of the product package, which the update summary carries for every node.
fn product_version(package_versions: &NodePackageVersions, package: &str) -> Vec<PackageVersion> {
    package_versions
        .versions
        .iter()
        .filter(|v| v.package == package && v.state == PackageState::Installed)
        .filter_map(|v| {
            v.version.as_ref().map(|version| PackageVersion {
                package: v.package.clone(),
                version: version.clone(),
            })
        })
        .collect()
}

fn map_pve_package_versions(
    node: String,
    packages: Vec<pve_api_types::InstalledPackage>,
) -> NodePackageVersions {
    let mut running_kernel = None;
    let mut running_version = None;
    let mut versions = Vec::new();

    for info in packages {
        match info.package.as_str() {
            "proxmox-ve" => running_kernel = info.running_kernel,
            "pve-manager" => running_version = info.manager_version,
            _ => (),
        }
        let state = match info.current_state {
            pve_api_types::InstalledPackageCurrentState::Installed => PackageState::Installed,
            pve_api_types::InstalledPackageCurrentState::ConfigFiles => {
                PackageState::ResidualConfig
            }
            _ => PackageState::NotCorrectlyInstalled,
        };
        versions.push(NodePackage {
            package: info.package,
            version: if state == PackageState::Installed {
                info.old_version
            } else {
                None
            },
            state,
        });
    }

    NodePackageVersions {
        node,
        last_refresh: proxmox_time::epoch_i64(),
        running_kernel,
        running_version,
        versions,
    }
}

fn map_pbs_package_versions(
    node: String,
    packages: Vec<pbs_api_types::APTUpdateInfo>,
) -> NodePackageVersions {
    let mut running_kernel = None;
    let mut running_version = None;
    let mut versions = Vec::new();

    for info in packages {
        // PBS only reports these as text, see `get_package_versions` in proxmox-apt.
        if let Some(extra) = info.extra_info.as_deref() {
            match info.package.as_str() {
                "proxmox-backup" => {
                    running_kernel = extra.strip_prefix("running kernel: ").map(str::to_owned)
                }
                "proxmox-backup-server" => {
                    running_version = extra.strip_prefix("running version: ").map(str::to_owned)
                }
                _ => (),
            }
        }
        versions.push(NodePackage {
            package: info.package,
            state: if info.old_version.is_some() {
                PackageState::Installed
            } else {
                PackageState::NotCorrectlyInstalled
            },
            version: info.old_version,
        });
    }

    NodePackageVersions {
        node,
        last_refresh: proxmox_time::epoch_i64(),
        running_kernel,
        running_version,
        versions,
    }
}

fn check_repository_status(
    config: &APTRepositoriesResult,
    active_subscription: bool,
) -> ProductRepositoryStatus {
    if !config.errors.is_empty() {
        return ProductRepositoryStatus::Error;
    }

    let summary = APTStandardRepoSummary::from_repos(&config.standard_repos);
    for handle in &summary.unrecognized {
        log::warn!("encountered unknown APT repository handle variant '{handle}'");
    }

    if !(summary.has_enterprise || summary.has_no_subscription || summary.has_test) {
        return ProductRepositoryStatus::NoProductRepository;
    }
    if (summary.has_enterprise || summary.has_ceph_enterprise) && !active_subscription {
        return ProductRepositoryStatus::MissingSubscriptionForEnterprise;
    }
    if summary.has_test
        || summary.has_no_subscription
        || summary.has_ceph_no_subscription
        || summary.has_ceph_test
    {
        return ProductRepositoryStatus::NonProductionReady;
    }
    ProductRepositoryStatus::Ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxmox_apt_api_types::APTStandardRepository;

    use ProductRepositoryStatus::{
        MissingSubscriptionForEnterprise, NoProductRepository, NonProductionReady,
    };

    fn repos_result(enabled: &[&str]) -> APTRepositoriesResult {
        APTRepositoriesResult {
            files: Vec::new(),
            digest: [0u8; 32].into(),
            infos: Vec::new(),
            errors: Vec::new(),
            standard_repos: enabled
                .iter()
                .map(|h| APTStandardRepository {
                    handle: h.parse().expect("test wire string must parse"),
                    status: Some(true),
                    name: String::new(),
                    description: String::new(),
                })
                .collect(),
        }
    }

    // Ceph variant used by the test rows below. Picked once so a release rotation
    // (Squid EOL, Tentacle EOL, Umbrella added, ...) only needs a single line change here.
    // api-types' `is_ceph_release` drift guard pins the per-variant bucketing already, so PDM
    // tests do not need to enumerate Ceph variants themselves.
    const CEPH_REL: &str = "ceph-tentacle";

    /// Rows here are limited to the cases not covered by the function structure itself.
    /// Trivial happy-path / single-field assertions just restate the if-statements and are
    /// omitted; api-types' `standard_repo_summary_buckets` already pins the summary helper.
    #[test]
    fn check_repository_status_arms() {
        let ceph_ent = format!("{CEPH_REL}-enterprise");
        let ceph_nosub = format!("{CEPH_REL}-no-subscription");
        for (label, enabled, sub, want) in [
            // (label, enabled handles, has-subscription, expected status)

            // The `has_enterprise || has_ceph_enterprise` OR: Ceph alone must still demand a sub.
            (
                "ceph enterprise without product sub",
                vec!["enterprise", &ceph_ent],
                false,
                MissingSubscriptionForEnterprise,
            ),
            // Cross-channel interaction: a Ceph no-subscription line dampens an otherwise-okay
            // product to NonProductionReady even with an active subscription.
            (
                "enterprise dampened by ceph no-sub",
                vec!["enterprise", &ceph_nosub],
                true,
                NonProductionReady,
            ),
            // Pin pre-existing limitations: a ceph-only / unknown-only host degrades to
            // NoProductRepository because the "has any product repo" predicate ignores both
            // has_ceph_* and summary.unrecognized. The planned follow-up will surface a
            // dedicated Unknown status; until then these rows make any silent change loud.
            ("ceph-only host", vec![&ceph_ent], true, NoProductRepository),
            (
                "unrecognized only",
                vec!["future-channel"],
                true,
                NoProductRepository,
            ),
        ] {
            let r = repos_result(&enabled);
            assert_eq!(check_repository_status(&r, sub), want, "{label}");
        }
    }

    #[test]
    fn summaries_of_remotes_changed_during_a_refresh() {
        use proxmox_schema::property_string::PropertyString;

        use pdm_api_types::Authid;
        use pdm_api_types::remotes::NodeUrl;

        let remote_of_type = |ty: RemoteType, id: &str, hostnames: &[&str]| Remote {
            ty,
            id: id.into(),
            nodes: hostnames
                .iter()
                .map(|hostname| {
                    PropertyString::new(NodeUrl {
                        hostname: hostname.to_string(),
                        fingerprint: None,
                    })
                })
                .collect(),
            authid: Authid::root_auth_id().clone(),
            token: String::new(),
            web_url: None,
            folder: None,
            disable: None,
        };
        let remote = |id: &str, hostnames: &[&str]| remote_of_type(RemoteType::Pve, id, hostnames);
        let mut config = SectionConfigData::default();
        for remote in [
            remote("same", &["a", "b"]),
            remote("reordered", &["b", "a"]),
            remote("readded", &["c"]),
            remote("added", &["a", "b", "c"]),
            remote("dropped", &["a"]),
            remote_of_type(RemoteType::Pbs, "type-changed", &["a"]),
            remote("unqueried", &["e"]),
            Remote {
                token: "other".into(),
                disable: Some(true),
                ..remote("edited", &["a"])
            },
        ] {
            config.insert(remote.id.clone(), remote);
        }
        let queried: HashMap<String, Remote> = [
            remote("same", &["a", "b"]),
            remote("reordered", &["a", "b"]),
            remote("readded", &["d"]),
            remote("added", &["a", "b"]),
            remote("dropped", &["a", "b"]),
            remote("type-changed", &["a"]),
            remote("removed", &["f"]),
            remote("edited", &["a"]),
        ]
        .into_iter()
        .map(|remote| (remote.id.clone(), remote))
        .collect();

        assert!(keep_summary(&config, &queried, "same"));
        assert!(keep_summary(&config, &queried, "reordered"));
        assert!(!keep_summary(&config, &queried, "readded"));
        assert!(!keep_summary(&config, &queried, "added"));
        assert!(!keep_summary(&config, &queried, "dropped"));
        assert!(!keep_summary(&config, &queried, "type-changed"));
        assert!(keep_summary(&config, &queried, "unqueried"));
        // other settings than the endpoints do not change what the remote's data is about
        assert!(keep_summary(&config, &queried, "edited"));
        assert!(!keep_summary(&config, &queried, "removed"));
    }

    #[test]
    fn keep_newer_stored_entry() {
        let now = 1000;
        for (label, stored, incoming, keep) in [
            ("newer stored entry", 900, 800, true),
            ("older stored entry", 800, 900, false),
            ("same timestamp, last writer wins", 900, 900, false),
            ("stored entry from this second", now, 900, true),
            (
                "stored entry from before a clock step back",
                now + 3600,
                900,
                false,
            ),
        ] {
            assert_eq!(keep_stored_entry(stored, incoming, now), keep, "{label}");
        }
    }

    #[test]
    fn version_probe_updates_only_the_product_and_has_its_own_lifetime() {
        let mut node = NodeUpdateSummary::from(&NodeUpdateInfo::default());
        node.last_refresh = 100;
        node.number_of_updates = 7;
        node.versions = vec![PackageVersion {
            package: "pve-manager".into(),
            version: "9.2.38".into(),
        }];
        assert!(version_is_recent(&node, 159));
        assert!(!version_is_recent(&node, 160));
        assert!(store_product_version(
            &mut node,
            RemoteType::Pve,
            Some("9.3.1".into()),
            160,
            160
        ));
        assert_eq!(node.product_version(RemoteType::Pve), Some("9.3.1"));
        assert_eq!((node.last_refresh, node.number_of_updates), (100, 7));
        assert!(version_is_recent(&node, 219));
        assert!(!version_is_recent(&node, 220));
        assert!(!store_product_version(
            &mut node,
            RemoteType::Pve,
            None,
            150,
            161
        ));

        let mut nodes = NodeUpdateSummaryWrapper::default();
        nodes.insert("n1".into(), node);
        let mut check = NodeUpdateSummary::from(&NodeUpdateInfo::default());
        check.last_refresh = 155;
        merge_node_summary(&mut nodes, "n1".into(), check, 155, 162);
        assert_eq!(nodes["n1"].last_refresh, 155);
        assert_eq!(nodes["n1"].product_version(RemoteType::Pve), Some("9.3.1"));
    }

    #[test]
    fn summary_publication_keeps_newer_success() {
        let success = |last_refresh| NodeUpdateSummary {
            last_refresh,
            ..NodeUpdateSummary::from(&NodeUpdateInfo::default())
        };
        let mut nodes = NodeUpdateSummaryWrapper::default();
        merge_node_summary(&mut nodes, "n1".into(), success(110), 110, 120);
        merge_node_summary(&mut nodes, "n1".into(), success(100), 100, 120);
        assert_eq!(nodes["n1"].last_refresh, 110);
        let error = node_error_summary(&anyhow::anyhow!("unreachable"));
        merge_node_summary(&mut nodes, "n1".into(), error.clone(), 100, 120);
        assert_eq!(nodes["n1"].last_refresh, 110);
        merge_node_summary(&mut nodes, "n1".into(), error, 115, 120);
        assert_eq!(nodes["n1"].status, NodeUpdateStatus::Error);
        merge_node_summary(&mut nodes, "n1".into(), success(120), 120, 120);
        assert_eq!(nodes["n1"].last_refresh, 120);
    }

    fn pbs_package(package: &str, installed: Option<&str>, extra: Option<&str>) -> APTUpdateInfo {
        APTUpdateInfo {
            package: package.into(),
            title: String::new(),
            arch: "amd64".into(),
            description: String::new(),
            version: installed.unwrap_or("unknown").into(),
            old_version: installed.map(str::to_owned),
            origin: String::new(),
            priority: String::new(),
            section: String::new(),
            extra_info: extra.map(str::to_owned),
        }
    }

    #[test]
    fn older_topology_keeps_recent_node_versions() {
        let mut versions: Vec<_> = [
            ("present", 10),
            ("removed", 10),
            ("same-second", 20),
            ("joined", 30),
        ]
        .into_iter()
        .map(|(node, last_refresh)| NodePackageVersions {
            node: node.into(),
            last_refresh,
            ..Default::default()
        })
        .collect();
        retain_current_node_versions(&mut versions, &["present".into()], 20);
        let names: Vec<_> = versions.iter().map(|entry| entry.node.as_str()).collect();
        assert_eq!(names, ["present", "same-second", "joined"]);
    }

    #[test]
    fn pve_package_installation_states() {
        for (state, expected) in [
            ("Installed", PackageState::Installed),
            ("NotInstalled", PackageState::NotCorrectlyInstalled),
            ("UnPacked", PackageState::NotCorrectlyInstalled),
            ("HalfConfigured", PackageState::NotCorrectlyInstalled),
            ("HalfInstalled", PackageState::NotCorrectlyInstalled),
            ("ConfigFiles", PackageState::ResidualConfig),
            ("Other", PackageState::NotCorrectlyInstalled),
        ] {
            let package = serde_json::from_value(serde_json::json!({
                "Package": "pve-manager", "Arch": "amd64", "CurrentState": state,
                "Description": "", "Origin": "", "Priority": "", "Section": "",
                "Title": "", "Version": "9.1.5", "OldVersion": "9.1.4",
            }))
            .unwrap();
            let versions = map_pve_package_versions("n1".into(), vec![package]);
            assert_eq!(versions.versions[0].state, expected, "{state}");
            let installed = expected == PackageState::Installed;
            assert_eq!(
                versions.versions[0].version.as_deref(),
                installed.then_some("9.1.4")
            );
            assert_eq!(
                product_version(&versions, "pve-manager").len(),
                usize::from(installed)
            );
        }
    }

    #[test]
    fn pbs_package_versions_running_info() {
        let versions = map_pbs_package_versions(
            "localhost".into(),
            vec![
                pbs_package(
                    "proxmox-backup",
                    Some("4.0.0"),
                    Some("running kernel: 6.17.2-1-pve"),
                ),
                pbs_package(
                    "proxmox-backup-server",
                    Some("4.0.19-1"),
                    Some("running version: 4.0.18"),
                ),
                // what proxmox-apt reports for a package it could not find
                pbs_package("zfsutils-linux", None, None),
            ],
        );

        assert_eq!(versions.running_kernel.as_deref(), Some("6.17.2-1-pve"));
        assert_eq!(versions.running_version.as_deref(), Some("4.0.18"));
        let packages: Vec<&str> = versions
            .versions
            .iter()
            .map(|v| v.package.as_str())
            .collect();
        assert_eq!(
            packages,
            ["proxmox-backup", "proxmox-backup-server", "zfsutils-linux"]
        );
        assert_eq!(
            versions.versions[2].state,
            PackageState::NotCorrectlyInstalled
        );
        assert_eq!(versions.versions[2].version, None);
        assert!(product_version(&versions, "zfsutils-linux").is_empty());
        assert_eq!(
            product_version(&versions, "proxmox-backup-server"),
            [PackageVersion {
                package: "proxmox-backup-server".into(),
                version: "4.0.19-1".into(),
            }]
        );
    }
}
