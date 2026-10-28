use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Error;
use futures::{StreamExt, stream};
use tokio::{
    sync::{
        OwnedSemaphorePermit, Semaphore,
        mpsc::{Receiver, Sender},
        oneshot,
    },
    task::JoinSet,
    time::{Interval, MissedTickBehavior},
};

use proxmox_section_config::typed::SectionConfigData;
use proxmox_sys::fs::CreateOptions;

use pdm_api_types::remotes::{Remote, RemoteType};
use pve_api_types::ClusterMetrics;

use crate::connection::PveClient;
use crate::context::PdmApplication;
use crate::metric_collection::rrd_task::CollectionStats;
use crate::parallel_fetcher::DEFAULT_MAX_CONNECTIONS_PER_REMOTE;
use crate::{remote_error, task_utils};

use super::{
    rrd_task::{
        FUTURE_DATAPOINT_TOLERANCE, RrdStoreRequest, RrdStoreResult, pve_data_source_type,
        pve_node_name,
    },
    state::{MetricCollectionState, RemoteStatus, WriteRetry},
};

/// Maximum cursor spread (seconds) folded into the single cluster-wide scrape without triggering a
/// targeted `node-list` backfill. Covers normal 10 s `pvestatd` tick stagger and minor cross-node
/// clock skew up to [`FUTURE_DATAPOINT_TOLERANCE`].
const NODE_CLUSTER_OVERLAP_WINDOW: i64 = 60;
/// Allow five minutes of cross-node skew when looking for recovered nodes. A targeted export can
/// then reach their retained history (~30 minutes, or 181 `pvestatd` generations).
const NODE_DISCOVERY_SKEW: i64 = 5 * 60;
const MAX_NODE_BACKFILL_AGE: i64 = 30 * 60 + NODE_DISCOVERY_SKEW;
/// Align discovery to ten-minute windows so frequent views need not widen every request.
const NODE_DISCOVERY_INTERVAL: i64 = 10 * 60;
/// Age gap (seconds) behind the cluster leader after which an unseen node cursor is pruned from
/// persisted state (for example after a node is permanently removed from a cluster).
const STALE_NODE_PRUNE_AGE: i64 = 24 * 60 * 60;

/// Location of the metric collection state file.
const METRIC_COLLECTION_STATE_FILE: &str = concat!(
    pdm_buildcfg::PDM_STATE_DIR_M!(),
    "/metric-collection-state.json"
);

pub const MAX_CONCURRENT_CONNECTIONS: usize = 20;

/// Minimum time between two collections from a remote.
pub const MIN_COLLECTION_INTERVAL: u64 = 10;
/// Delay before retrying a failed collection for a view or an incomplete PVE node backfill.
const FAILED_COLLECTION_RETRY_INTERVAL: u64 = 120;

/// Control messages for the metric collection task.
pub(super) enum ControlMsg {
    TriggerMetricCollection(Vec<String>, oneshot::Sender<()>),
    /// Collect a remote's newest metrics for a view, unless it was attempted recently.
    CollectForView(String, oneshot::Sender<()>),
    /// Drop the collection state of a removed remote.
    ForgetRemote(String),
    ReloadInterval,
}

/// Task which periodically collects metrics from all remotes and stores
/// them in the local metrics database.
pub(super) struct RemoteMetricCollectionTask {
    app: PdmApplication,
    state: MetricCollectionState,
    metric_data_tx: Sender<RrdStoreRequest>,
    control_message_rx: Receiver<ControlMsg>,
}

impl RemoteMetricCollectionTask {
    /// Create a new metric collection task.
    pub(super) fn new(
        app: PdmApplication,
        metric_data_tx: Sender<RrdStoreRequest>,
        control_message_rx: Receiver<ControlMsg>,
    ) -> Result<Self, Error> {
        let state = load_state()?;

        Ok(Self {
            app,
            state,
            metric_data_tx,
            control_message_rx,
        })
    }

    /// Run the metric collection task.
    ///
    /// This function never returns.
    #[tracing::instrument(skip_all, name = "metric_collection_task")]
    pub(super) async fn run(&mut self) {
        let interval = collection_interval();
        let (mut timer, first_tick) = Self::setup_timer(interval);

        log::debug!(
            "metric collection starting up. Collection interval set to {interval} seconds."
        );
        // Check and fetch any remote which would be overdue by the time the
        // timer first fires.
        if let Some(remote_config) = Self::load_remote_config() {
            self.fetch_overdue(&remote_config, first_tick, interval)
                .await;
        }

        loop {
            tokio::select! {
                _ = timer.tick() => {
                    // Direct edits to node.cfg do not send a control message.
                    Self::refresh_interval(&mut timer, collection_interval);
                    self.handle_tick().await;
                }

                Some(message) = self.control_message_rx.recv() => {
                    self.handle_control_message(message, &mut timer).await;
                }
            }

            if let Err(err) = self.state.save() {
                log::error!("could not update metric collection state: {err}");
            }
        }
    }

    fn refresh_interval(timer: &mut Interval, configured_interval: impl FnOnce() -> u64) {
        let interval = configured_interval();
        if interval != timer.period().as_secs() {
            log::info!("metric collection interval changed to {interval} seconds");
            (*timer, _) = Self::setup_timer(interval);
        }
    }

    /// Handle a timer tick.
    async fn handle_tick(&mut self) {
        log::debug!("starting metric collection from all remotes - triggered by timer");

        if let Some(remotes) = Self::load_remote_config() {
            self.cleanup_removed_remotes_from_state(&remotes);

            let now = Instant::now();
            let to_fetch = remotes
                .iter()
                .map(|(name, _)| name.into())
                .collect::<Vec<String>>();
            self.fetch_remotes(&remotes, &to_fetch).await;
            let elapsed = now.elapsed();

            if let Err(err) = self
                .metric_data_tx
                .send(RrdStoreRequest::CollectionStats {
                    timestamp: proxmox_time::epoch_i64(),
                    stats: CollectionStats {
                        // TODO: use as_millis_f64 once stabilized
                        total_time: elapsed.as_secs_f64() * 1000.,
                    },
                })
                .await
            {
                log::error!("could not send collection stats to rrd task: {err}");
            }
        }
    }

    async fn handle_control_message(&mut self, message: ControlMsg, timer: &mut Interval) {
        let (to_fetch, done_tx) = match message {
            ControlMsg::TriggerMetricCollection(remotes, done_tx) => {
                log::debug!(
                    "starting metric collection for {remotes:?} - triggered by control message"
                );
                (remotes, done_tx)
            }
            ControlMsg::CollectForView(remote, done_tx) => {
                if !self.view_collection_due(&remote) {
                    let _ = done_tx.send(());
                    return;
                }
                log::debug!(
                    "starting metric collection for remote '{remote}' - triggered by a view"
                );
                (vec![remote], done_tx)
            }
            ControlMsg::ReloadInterval => {
                Self::refresh_interval(timer, collection_interval);
                return;
            }
            ControlMsg::ForgetRemote(remote) => {
                // The cleanup on each tick misses a remote that was added again in between.
                self.state.retain(|name| *name != remote);
                return;
            }
        };

        if let Some(remotes) = Self::load_remote_config() {
            self.fetch_remotes(&remotes, &to_fetch).await;

            // We don't care about the result, if the caller does not wait for the result, it
            // might have dropped the receiver already.
            let _ = done_tx.send(());
        }
    }

    /// Check whether a collection for a view should fetch a remote, based on its last attempt.
    ///
    /// Views request a collection whenever they load, and requests are handled one at a time, so
    /// those that queued up during an attempt must not each start another one. A remote whose last
    /// attempt failed is only retried after [`FAILED_COLLECTION_RETRY_INTERVAL`], as an unreachable
    /// remote can block the collection loop for a full request timeout per endpoint. Explicit
    /// triggers and the periodic collection retry it regardless.
    fn view_collection_due(&self, remote: &str) -> bool {
        let Some(status) = self.state.get_status(remote) else {
            return true;
        };

        let interval = if status.error.is_some() {
            FAILED_COLLECTION_RETRY_INTERVAL
        } else {
            MIN_COLLECTION_INTERVAL
        };

        let due = proxmox_time::epoch_i64() - status.last_attempt.unwrap_or(0) >= interval as i64;
        if !due {
            log::debug!(
                "skipping metric collection for remote '{remote}' - last attempt was too recent"
            );
        }
        due
    }

    fn cleanup_removed_remotes_from_state(&mut self, remotes: &SectionConfigData<Remote>) {
        self.state.retain(|remote| remotes.get(remote).is_some());
    }

    /// Set up a [`tokio::time::Interval`] instance with the provided interval.
    /// The timer will be aligned, e.g. an interval of `60` will let the timer
    /// fire at minute boundaries.
    ///
    /// The return values are a tuple of the [`tokio::time::Interval`] timer instance
    /// and the [`std::time::Instant`] at which the timer first fires.
    fn setup_timer(interval: u64) -> (Interval, Instant) {
        log::debug!("setting metric collection interval timer to {interval} seconds.",);
        let mut timer = tokio::time::interval(Duration::from_secs(interval));

        // If we miss a tick because a previous collection run took too long, we want to
        // tick as soon as possible, but we do not need to repeat missing ticks.
        // We do want to stay aligned, though.
        // https://docs.rs/tokio/latest/tokio/time/enum.MissedTickBehavior.html#variant.Skip
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let first_run = task_utils::next_aligned_instant(interval);
        timer.reset_at(first_run.into());

        (timer, first_run)
    }

    /// Convenience helper to load `remote.cfg`, logging the error
    /// and returning `None` if the config could not be read.
    fn load_remote_config() -> Option<SectionConfigData<Remote>> {
        match pdm_config::remotes::config() {
            Ok((remotes, _)) => Some(remotes),
            Err(e) => {
                log::error!("failed to collect metrics, could not read remotes.cfg: {e}");
                None
            }
        }
    }

    /// Fetch metric data from a provided list of remotes concurrently, using at most
    /// [`MAX_CONCURRENT_CONNECTIONS`] connections at once.
    async fn fetch_remotes(
        &mut self,
        remote_config: &SectionConfigData<Remote>,
        remotes_to_fetch: &[String],
    ) {
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
        let mut handles = JoinSet::new();

        let now = proxmox_time::epoch_i64();

        for remote_name in remotes_to_fetch {
            let Some(remote) = remote_config
                .get(remote_name)
                .filter(|remote| !remote.is_disabled())
            else {
                continue;
            };
            let status = self
                .state
                .get_status(remote_name)
                .cloned()
                .unwrap_or_default();

            if now - status.last_collection.unwrap_or(0) < MIN_COLLECTION_INTERVAL as i64 {
                log::debug!(
                    "skipping metric collection for remote '{remote_name}' - data is recent enough"
                );
                continue;
            }

            // unwrap is okay here, acquire_* will only fail if `close` has been
            // called on the semaphore.
            let permit = Arc::clone(&semaphore).acquire_owned().await.unwrap();

            log::debug!("fetching remote '{}'", remote.id);
            handles.spawn(Self::fetch_single_remote(
                self.app.clone(),
                remote.clone(),
                status,
                self.metric_data_tx.clone(),
                permit,
                proxmox_time::epoch_i64,
            ));
        }

        while let Some(res) = handles.join_next().await {
            match res {
                Ok((name, status)) => {
                    self.state.set_status(name, status);
                }
                Err(err) => {
                    log::error!("join error for metric collection task for remote: {err}")
                }
            }
        }
    }

    /// Fetch metric data from remotes which are overdue for collection.
    ///
    /// Use this on startup of the metric collection loop.
    async fn fetch_overdue(
        &mut self,
        remote_config: &SectionConfigData<Remote>,
        next_run: Instant,
        collection_interval: u64,
    ) {
        let left_until_scheduled = next_run - Instant::now();
        let now = proxmox_time::epoch_i64();

        let mut overdue = Vec::new();

        for (remote, config) in remote_config.iter() {
            if config.is_disabled() {
                continue;
            }
            let last_collection = self
                .state
                .get_status(remote)
                .and_then(|s| s.last_collection)
                .unwrap_or(0);

            let diff = now - last_collection;

            if diff + left_until_scheduled.as_secs() as i64 > collection_interval as i64 {
                log::debug!(
                    "starting metric collection for remote '{remote}' - triggered because collection is overdue"
                );
                overdue.push(remote.into());
            }
        }
        self.fetch_remotes(remote_config, &overdue).await;
    }

    /// Fetch a single remote.
    #[tracing::instrument(skip_all, fields(remote = remote.id), name = "metric_collection_task")]
    async fn fetch_single_remote(
        app: PdmApplication,
        remote: Remote,
        mut status: RemoteStatus,
        sender: Sender<RrdStoreRequest>,
        _permit: OwnedSemaphorePermit,
        epoch_now: impl Fn() -> i64,
    ) -> (String, RemoteStatus) {
        let now = epoch_now();

        let res: Result<RrdStoreResult, Error> = async {
            match remote.ty {
                RemoteType::Pve => {
                    let client = app.client_factory().make_pve_client(&remote)?;
                    let (metrics, store_request_at, duration) = collect_pve_metrics(
                        &remote.id,
                        &mut status,
                        client.as_ref(),
                        now,
                        &epoch_now,
                    )
                    .await?;

                    let (result_tx, result_rx) = oneshot::channel();
                    sender
                        .send(RrdStoreRequest::Pve {
                            remote: remote.id.clone(),
                            metrics,
                            channel: result_tx,
                            // TODO: use as_millis_f64 once stabilized
                            response_time: duration.as_secs_f64() * 1000.,
                            request_at: store_request_at,
                        })
                        .await?;

                    result_rx.await.map_err(Error::from)
                }
                RemoteType::Pbs => {
                    let start = Instant::now();
                    let client = app.client_factory().make_pbs_client(&remote)?;
                    let metrics = client
                        .metrics(
                            Some(true),
                            Some(write_retry_start(&status, status.most_recent_datapoint)),
                        )
                        .await?;

                    let duration = start.elapsed();

                    let (result_tx, result_rx) = oneshot::channel();
                    sender
                        .send(RrdStoreRequest::Pbs {
                            remote: remote.id.clone(),
                            metrics,
                            channel: result_tx,
                            // TODO: use as_millis_f64 once stabilized
                            response_time: duration.as_secs_f64() * 1000.,
                            request_at: now,
                        })
                        .await?;

                    result_rx.await.map_err(Error::from)
                }
            }
        }
        .await;

        match res {
            Ok(result) => {
                // A response without usable datapoints reports 0, which must not reset the cursor
                // and make the next collection request the remote's whole history.
                let held = apply_rrd_result(&mut status, result, now);
                if remote.ty == RemoteType::Pve {
                    prune_stale_node_cursors(&mut status, &held);
                }
                status.last_collection = Some(now);
                status.error = None;
            }
            Err(err) => {
                let err = remote_error::describe_error(&err);
                log::error!("could not collect metrics for '{}': {err}", remote.id);
                status.error = Some(err);
            }
        }
        status.last_attempt = Some(epoch_now());

        (remote.id, status)
    }
}

async fn collect_pve_metrics(
    remote: &str,
    status: &mut RemoteStatus,
    client: &PveClient,
    collection_at: i64,
    epoch_now: impl Fn() -> i64,
) -> Result<(ClusterMetrics, i64, Duration), Error> {
    let export = async |nodes, start_time| {
        let mut metrics = client
            .cluster_metrics_export(Some(true), Some(false), nodes, Some(start_time))
            .await?;
        let received_at = epoch_now();
        let cutoff = received_at + FUTURE_DATAPOINT_TOLERANCE;
        let count = metrics.data.len();
        metrics.data.retain(|dp| dp.timestamp <= cutoff);
        let skipped = count - metrics.data.len();
        if skipped > 0 {
            log::warn!(
                "ignored {skipped} future-dated metric datapoint(s) from {remote:?} (clock skew?)"
            );
        }
        Ok::<_, Error>((metrics, received_at))
    };

    let cluster_start = plan_pve_cluster_start_time(status, collection_at);
    let cluster_start = write_retry_start(status, cluster_start);
    let start = tokio::time::Instant::now();
    let (mut metrics, mut received_at) = export(None, cluster_start).await?;
    let now = tokio::time::Instant::now();
    let mut duration = now - start;
    status.backfill_retry_after.retain(|_, retry| *retry > now);
    let (mut due, mut unresolved): (BTreeMap<_, _>, BTreeMap<_, _>) =
        plan_pve_backfill(status, cluster_start, &metrics.data)
            .into_iter()
            .partition(|(node, _)| !status.backfill_retry_after.contains_key(node));
    if let Some(&backfill_start) = due.values().min() {
        let node_list = due.keys().map(String::as_str).collect::<Vec<_>>().join(",");
        let count = metrics.data.len();
        let mut merge = |(backfill, at): (ClusterMetrics, i64), due: &mut BTreeMap<String, i64>| {
            received_at = received_at.max(at);
            for dp in &backfill.data {
                if dp.timestamp > 0 && pve_data_source_type(dp.ty).is_some() {
                    if let Some(node) = pve_node_name(&dp.id) {
                        due.remove(node);
                    }
                }
            }
            metrics.data.extend(backfill.data);
        };
        let start = tokio::time::Instant::now();
        match export(Some(node_list), backfill_start).await {
            Ok(reply) => merge(reply, &mut due),
            Err(err) => {
                log::warn!("could not backfill lagging node metrics from '{remote}': {err}");
                // PVE rejects the entire list if a node left since the cluster export.
                if due.len() > 1 {
                    let mut replies = stream::iter(due.clone())
                        .map(|(node, start)| export(Some(node), start))
                        .buffer_unordered(DEFAULT_MAX_CONNECTIONS_PER_REMOTE);
                    while let Some(reply) = replies.next().await {
                        match reply {
                            Ok(reply) => merge(reply, &mut due),
                            Err(err) => log::warn!("node backfill failed for '{remote}': {err}"),
                        }
                    }
                }
            }
        }
        duration += start.elapsed();
        if metrics.data.len() > count {
            // A migrated guest shares one RRD across nodes. Write its older samples first within
            // this merged batch, regardless of which export supplied them.
            metrics.data.sort_by(|a, b| {
                a.timestamp
                    .cmp(&b.timestamp)
                    .then_with(|| a.id.cmp(&b.id))
                    .then_with(|| a.metric.cmp(&b.metric))
            });
            metrics.data.dedup_by(|a, b| {
                a.timestamp == b.timestamp && a.id == b.id && a.metric == b.metric
            });
        }
        let retry =
            tokio::time::Instant::now() + Duration::from_secs(FAILED_COLLECTION_RETRY_INTERVAL);
        status
            .backfill_retry_after
            .extend(due.keys().map(|node| (node.clone(), retry)));
        unresolved.append(&mut due);
    }

    if !unresolved.is_empty() {
        // Only node and storage series identify their node, so only those can be held for retry.
        metrics
            .data
            .retain(|dp| pve_node_name(&dp.id).is_none_or(|node| !unresolved.contains_key(node)));
    }
    Ok((metrics, received_at, duration))
}

/// Choose the `start-time` for the cluster-wide PVE export.
///
/// Normally starts at the earliest cursor within [`NODE_CLUSTER_OVERLAP_WINDOW`] of the leader so
/// tick stagger and minor clock skew stay on a single request, while lagging or offline nodes do
/// not force healthy peers to re-export deep history. Falls back to `status.most_recent_datapoint`
/// on fresh or legacy state without per-node cursors. When PDM collects more frequently than the
/// discovery skew, widen the first request in each new window to find returning slow-clock peers.
fn plan_pve_cluster_start_time(status: &RemoteStatus, now: i64) -> i64 {
    let Some(&max_ts) = status.node_most_recent_datapoint.values().max() else {
        return status.most_recent_datapoint;
    };

    if status.last_collection.is_some_and(|last| {
        now.saturating_sub(last) < NODE_DISCOVERY_SKEW
            && last / NODE_DISCOVERY_INTERVAL != now / NODE_DISCOVERY_INTERVAL
    }) {
        return max_ts.saturating_sub(NODE_DISCOVERY_SKEW).max(0);
    }

    status
        .node_most_recent_datapoint
        .values()
        .copied()
        .filter(|&ts| max_ts.saturating_sub(ts) <= NODE_CLUSTER_OVERLAP_WINDOW)
        .min()
        .unwrap_or(max_ts)
}

/// Determine which responding nodes in a cluster-wide export need a targeted backfill before
/// committing the batch to RRD.
///
/// A responding node needs backfill if its previous cursor is older than `cluster_start_time`, or
/// if it has no cursor yet on an already-initialized remote. Lookback is bounded to
/// [`MAX_NODE_BACKFILL_AGE`] behind the newest valid observed timestamp so long outages still
/// recover the full retained ring buffer.
fn plan_pve_backfill(
    status: &RemoteStatus,
    cluster_start_time: i64,
    metrics: &[pve_api_types::ClusterMetricsData],
) -> BTreeMap<String, i64> {
    if cluster_start_time <= 0 || status.node_most_recent_datapoint.is_empty() {
        return BTreeMap::new();
    }

    let mut responded_nodes = BTreeSet::new();
    let mut max_ts = status
        .node_most_recent_datapoint
        .values()
        .copied()
        .max()
        .unwrap_or(0);

    for dp in metrics {
        if dp.timestamp <= 0 || pve_data_source_type(dp.ty).is_none() {
            continue;
        }
        max_ts = max_ts.max(dp.timestamp);
        if let Some(node) = pve_node_name(&dp.id) {
            responded_nodes.insert(node);
        }
    }

    let min_backfill_bound = max_ts.saturating_sub(MAX_NODE_BACKFILL_AGE);
    let mut nodes_to_backfill = BTreeMap::new();

    for node in responded_nodes {
        let prev_cursor = status.node_most_recent_datapoint.get(node).copied();
        let target_start = prev_cursor.unwrap_or(0).max(min_backfill_bound);
        if target_start < cluster_start_time {
            nodes_to_backfill.insert(node.to_owned(), target_start);
        }
    }

    nodes_to_backfill
}

fn write_retry_start(status: &RemoteStatus, start: i64) -> i64 {
    status
        .write_retries
        .values()
        .filter_map(|retry| retry.retry_from)
        .fold(start, i64::min)
}

fn apply_rrd_result(
    status: &mut RemoteStatus,
    result: RrdStoreResult,
    now: i64,
) -> BTreeSet<String> {
    let mut hold_global = false;
    let mut held = BTreeSet::new();
    status
        .write_retries
        .retain(|path, _| result.failures.contains_key(path));
    for (path, failure) in result.failures {
        // A backfill can supply a guest sample older than the global cursor. The export's start
        // is exclusive, so retry from before that sample even if all node cursors have advanced.
        let mut start = failure.timestamp.saturating_sub(1).max(0);
        if failure.node.is_none() {
            start = start.min(status.most_recent_datapoint);
        }
        let retry = status.write_retries.entry(path.clone()).or_insert_with(|| {
            log::warn!("could not store metrics in '{path}': {:#}", failure.error);
            WriteRetry {
                since: now,
                retry_from: Some(start),
            }
        });
        // Limit retries to one PVE history window, even for remotes that retain data longer.
        if retry.retry_from.is_none() || now.saturating_sub(retry.since) >= MAX_NODE_BACKFILL_AGE {
            if retry.retry_from.take().is_some() {
                log::error!(
                    "giving up on missing samples for '{path}': {:#}",
                    failure.error
                );
            }
            continue;
        }
        retry.retry_from = Some(start);
        if let Some(node) = failure.node {
            held.insert(node);
        } else {
            hold_global = true;
        }
    }
    if !hold_global {
        status.most_recent_datapoint = status
            .most_recent_datapoint
            .max(result.most_recent_timestamp);
    }

    for (node, ts) in result.node_most_recent_timestamps {
        if ts > 0 && !held.contains(&node) {
            status
                .node_most_recent_datapoint
                .entry(node)
                .and_modify(|cur| *cur = (*cur).max(ts))
                .or_insert(ts);
        }
    }
    held
}

fn prune_stale_node_cursors(status: &mut RemoteStatus, held: &BTreeSet<String>) {
    let Some(&max_ts) = status.node_most_recent_datapoint.values().max() else {
        return;
    };
    status.node_most_recent_datapoint.retain(|node, ts| {
        max_ts.saturating_sub(*ts) <= STALE_NODE_PRUNE_AGE || held.contains(node)
    });
}

/// Get the configured metric collection interval, falling back to the default if reading the node
/// config fails.
pub(super) fn collection_interval() -> u64 {
    match pdm_config::node::config() {
        Ok((config, _)) => config.metric_collection_interval(),
        Err(err) => {
            let interval = pdm_api_types::METRIC_COLLECTION_INTERVAL_DEFAULT;
            log::error!(
                "could not read node config, collecting metrics every {interval} seconds - {err:#}"
            );
            interval
        }
    }
}

/// Load the metric collection state file.
pub(super) fn load_state() -> Result<MetricCollectionState, Error> {
    let api_uid = pdm_config::api_user()?.uid;
    let api_gid = pdm_config::api_group()?.gid;

    let file_options = CreateOptions::new().owner(api_uid).group(api_gid);

    Ok(MetricCollectionState::new(
        METRIC_COLLECTION_STATE_FILE.into(),
        file_options,
    ))
}

#[cfg(test)]
pub(super) mod tests {
    use anyhow::bail;
    use http::StatusCode;

    use pdm_api_types::Authid;
    use proxmox_client::Client;
    use pve_api_types::{ClusterMetrics, ClusterMetricsData};

    use crate::{
        connection::{ClientFactory, PveClient},
        context::ContextFactory,
        metric_collection::rrd_task::store_pve_datapoints,
        pbs_client::PbsClient,
    };

    use super::*;

    pub(crate) fn get_create_options() -> CreateOptions {
        CreateOptions::new()
            .owner(nix::unistd::Uid::effective())
            .group(nix::unistd::Gid::effective())
            .perm(nix::sys::stat::Mode::from_bits_truncate(0o600))
    }

    struct TestClientFactory(Option<Arc<PveClient>>);

    #[async_trait::async_trait]
    impl ClientFactory for TestClientFactory {
        fn make_pve_client(&self, remote: &Remote) -> Result<Arc<PveClient>, Error> {
            Ok(self.0.clone().unwrap_or_else(|| {
                Arc::new(TestPveClient {
                    fail: remote.id.contains("fail"),
                    now: NOW,
                })
            }))
        }
        /// Create a new API client for PVE remotes, but with a specific endpoint.
        fn make_pve_client_with_endpoint(
            &self,
            _remote: &Remote,
            _target_endpoint: Option<&str>,
        ) -> Result<Arc<PveClient>, Error> {
            bail!("not implemented")
        }

        fn make_pbs_client(&self, _remote: &Remote) -> Result<Box<PbsClient>, Error> {
            bail!("not implemented")
        }

        fn make_raw_client(&self, _remote: &Remote) -> Result<Box<Client>, Error> {
            bail!("not implemented")
        }

        async fn make_pve_client_and_login(
            &self,
            _remote: &Remote,
        ) -> Result<Arc<PveClient>, Error> {
            bail!("not implemented")
        }

        async fn make_pbs_client_and_login(
            &self,
            _remote: &Remote,
        ) -> Result<Box<PbsClient<Client>>, Error> {
            bail!("not implemented")
        }
    }

    struct TestPveClient {
        now: i64,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl pve_api_types::client::PveClient for TestPveClient {
        /// Retrieve metrics of the cluster.
        async fn cluster_metrics_export(
            &self,
            _history: Option<bool>,
            _local_only: Option<bool>,
            _node_list: Option<String>,
            start_time: Option<i64>,
        ) -> Result<ClusterMetrics, proxmox_client::Error> {
            if self.fail {
                return Err(proxmox_client::Error::Api(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error".into(),
                ));
            }

            let mut time = start_time.unwrap_or(0);
            time = time.max(self.now - (30 * 60));
            let mut data = Vec::new();

            use pve_api_types::ClusterMetricsDataType::*;

            while time < self.now {
                let point = |id: &str, metric: &str, timestamp, ty| ClusterMetricsData {
                    id: id.into(),
                    metric: metric.into(),
                    timestamp,
                    ty,
                    value: 0.1,
                };

                for i in 0..5 {
                    let id = format!("node/node-{i}");
                    data.push(point(&id, "cpu_current", time, Gauge));
                }

                // Advance time by 10 seconds
                time += 10;
            }

            Ok(ClusterMetrics { data })
        }
    }

    fn pve_remote(id: &str) -> Remote {
        Remote {
            ty: RemoteType::Pve,
            id: id.into(),
            nodes: Vec::new(),
            authid: Authid::root_auth_id().clone(),
            token: String::new(),
            web_url: None,
            folder: None,
            disable: None,
        }
    }

    fn make_remote_config() -> SectionConfigData<Remote> {
        let mut sections = SectionConfigData::default();

        for i in 0..4 {
            let status = if i >= 2 { "fail" } else { "pass" };
            let name = format!("pve-{i}-{status}");

            sections.insert(name.clone(), pve_remote(&name));
        }

        sections
    }

    fn store_result(remote: &str, metrics: &ClusterMetrics, request_at: i64) -> RrdStoreResult {
        store_pve_datapoints(remote, metrics, request_at, |_, _, _, _| Ok(()))
    }

    async fn fake_rrd_task(mut rx: Receiver<RrdStoreRequest>) -> u32 {
        let mut number_of_requests = 0;

        while let Some(request) = rx.recv().await {
            number_of_requests += 1;

            if let RrdStoreRequest::Pve {
                remote,
                metrics,
                request_at,
                channel,
                ..
            } = request
            {
                let _ = channel.send(store_result(&remote, &metrics, request_at));
            }
        }

        number_of_requests
    }

    const NOW: i64 = 1000;

    struct TestContextFactory();

    impl ContextFactory for TestContextFactory {
        fn make_client_factory(&self) -> Result<Arc<dyn ClientFactory + Send + Sync>, Error> {
            Ok(Arc::new(TestClientFactory(None)))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shorter_interval_replaces_the_pending_tick() {
        let old = Duration::from_secs(900);
        let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + old, old);
        RemoteMetricCollectionTask::refresh_interval(&mut timer, || 60);
        tokio::time::timeout(Duration::from_secs(61), timer.tick())
            .await
            .expect("waited for the old interval");
        assert_eq!(timer.period(), Duration::from_secs(60));
    }

    #[tokio::test]
    async fn test_fetch_remotes_updates_state() {
        let (tx, rx) = tokio::sync::mpsc::channel(10);
        let handle = tokio::task::spawn(fake_rrd_task(rx));

        let config = make_remote_config();

        let state_file = tempfile::NamedTempFile::new().unwrap();
        let state = MetricCollectionState::new(state_file.path().into(), get_create_options());

        let (_control_tx, control_rx) = tokio::sync::mpsc::channel(10);

        let app = TestContextFactory().make_pdm_application().unwrap();

        let mut task = RemoteMetricCollectionTask {
            app,
            state,
            metric_data_tx: tx,
            control_message_rx: control_rx,
        };

        // Act
        let to_fetch = config
            .iter()
            .map(|(name, _)| name.into())
            .collect::<Vec<String>>();
        task.fetch_remotes(&config, &to_fetch).await;

        // Assert
        for remote in &to_fetch {
            let status = task.state.get_status(remote).unwrap();

            // Our faked PVE client will return an error if the remote name contains
            // 'fail'.
            if remote.contains("fail") {
                assert!(
                    status
                        .error
                        .as_ref()
                        .unwrap()
                        .contains("internal server error")
                );
                assert_eq!(status.last_collection, None);
            } else {
                assert!(NOW - status.most_recent_datapoint <= 10);
                assert!(status.error.is_none());
            }
        }

        drop(task);
        assert_eq!(handle.await.unwrap(), 2);
    }

    #[tokio::test]
    async fn test_empty_response_keeps_most_recent_datapoint() {
        let (tx, rx) = tokio::sync::mpsc::channel(10);
        let handle = tokio::task::spawn(fake_rrd_task(rx));

        let config = make_remote_config();

        let state_file = tempfile::NamedTempFile::new().unwrap();
        let mut state = MetricCollectionState::new(state_file.path().into(), get_create_options());

        // The faked PVE client returns no datapoints at or after its current time.
        state.set_status(
            "pve-0-pass".into(),
            RemoteStatus {
                most_recent_datapoint: NOW,
                ..Default::default()
            },
        );

        let (_control_tx, control_rx) = tokio::sync::mpsc::channel(10);

        let app = TestContextFactory().make_pdm_application().unwrap();

        let mut task = RemoteMetricCollectionTask {
            app,
            state,
            metric_data_tx: tx,
            control_message_rx: control_rx,
        };

        task.fetch_remotes(&config, &["pve-0-pass".into()]).await;

        let status = task.state.get_status("pve-0-pass").unwrap();
        assert!(status.error.is_none());
        assert!(status.last_collection.is_some());
        assert_eq!(status.most_recent_datapoint, NOW);

        drop(task);
        assert_eq!(handle.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_view_collection_due() {
        let (tx, rx) = tokio::sync::mpsc::channel(10);
        let handle = tokio::task::spawn(fake_rrd_task(rx));

        let config = make_remote_config();

        let state_file = tempfile::NamedTempFile::new().unwrap();
        let state = MetricCollectionState::new(state_file.path().into(), get_create_options());

        let (_control_tx, control_rx) = tokio::sync::mpsc::channel(10);

        let app = TestContextFactory().make_pdm_application().unwrap();

        let mut task = RemoteMetricCollectionTask {
            app,
            state,
            metric_data_tx: tx,
            control_message_rx: control_rx,
        };

        assert!(task.view_collection_due("pve-0-pass"));
        assert!(task.view_collection_due("pve-2-fail"));

        task.fetch_remotes(&config, &["pve-0-pass".into(), "pve-2-fail".into()])
            .await;

        assert!(!task.view_collection_due("pve-0-pass"));
        assert!(!task.view_collection_due("pve-2-fail"));

        let move_last_attempt_back =
            |task: &mut RemoteMetricCollectionTask, remote: &str, seconds: u64| {
                let mut status = task.state.get_status(remote).unwrap().clone();
                status.last_attempt = Some(status.last_attempt.unwrap() - seconds as i64);
                task.state.set_status(remote.into(), status);
            };

        move_last_attempt_back(&mut task, "pve-0-pass", MIN_COLLECTION_INTERVAL);
        move_last_attempt_back(&mut task, "pve-2-fail", MIN_COLLECTION_INTERVAL);
        assert!(task.view_collection_due("pve-0-pass"));
        assert!(!task.view_collection_due("pve-2-fail"));

        move_last_attempt_back(&mut task, "pve-2-fail", FAILED_COLLECTION_RETRY_INTERVAL);
        assert!(task.view_collection_due("pve-2-fail"));

        drop(task);
        assert_eq!(handle.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_forget_remote() {
        let (tx, _rx) = tokio::sync::mpsc::channel(10);
        let state_file = tempfile::NamedTempFile::new().unwrap();
        let mut state = MetricCollectionState::new(state_file.path().into(), get_create_options());
        for remote in ["pve-0-pass", "pve-1-pass"] {
            state.set_status(
                remote.into(),
                RemoteStatus {
                    last_collection: Some(NOW),
                    ..Default::default()
                },
            );
        }
        let (_control_tx, control_rx) = tokio::sync::mpsc::channel(10);
        let app = TestContextFactory().make_pdm_application().unwrap();

        let mut task = RemoteMetricCollectionTask {
            app,
            state,
            metric_data_tx: tx,
            control_message_rx: control_rx,
        };

        let (mut timer, _) = RemoteMetricCollectionTask::setup_timer(60);
        task.handle_control_message(ControlMsg::ForgetRemote("pve-0-pass".into()), &mut timer)
            .await;

        assert!(task.state.get_status("pve-0-pass").is_none());
        assert!(task.state.get_status("pve-1-pass").is_some());
    }

    #[tokio::test]
    async fn test_fetch_overdue() {
        let (tx, rx) = tokio::sync::mpsc::channel(10);
        let handle = tokio::task::spawn(fake_rrd_task(rx));

        let config = make_remote_config();

        let state_file = tempfile::NamedTempFile::new().unwrap();

        let mut state = MetricCollectionState::new(state_file.path().into(), get_create_options());

        let app = TestContextFactory().make_pdm_application().unwrap();

        let now = proxmox_time::epoch_i64();

        // This one should be fetched
        state.set_status(
            "pve-0-pass".into(),
            RemoteStatus {
                last_collection: Some(now - 35),
                ..Default::default()
            },
        );
        // This one should *not* be fetched
        state.set_status(
            "pve-1-pass".into(),
            RemoteStatus {
                last_collection: Some(now - 25),
                ..Default::default()
            },
        );

        let (_control_tx, control_rx) = tokio::sync::mpsc::channel(10);

        let mut task = RemoteMetricCollectionTask {
            app,
            state,
            metric_data_tx: tx,
            control_message_rx: control_rx,
        };

        let next_collection = Instant::now() + Duration::from_secs(30);

        // Act
        task.fetch_overdue(&config, next_collection, 60).await;

        // Assert
        let status = task.state.get_status("pve-0-pass").unwrap();
        assert!(status.last_collection.unwrap() - now >= 0);

        let status = task.state.get_status("pve-1-pass").unwrap();
        assert_eq!(status.last_collection.unwrap(), now - 25);

        drop(task);
        assert_eq!(handle.await.unwrap(), 1);
    }

    mod cursors;
}
