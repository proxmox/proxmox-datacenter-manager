use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Error;
use futures::{StreamExt, stream::FuturesUnordered};
use pve_api_types::ClusterTask;
use tokio::{sync::Semaphore, task::JoinSet};

use pdm_api_types::remotes::{Remote, RemoteType};
use pdm_api_types::{NativeUpid, REMOTE_TASK_MAX_DAYS_DEFAULT, RemoteUpid};
use proxmox_section_config::typed::SectionConfigData;

use crate::connection;
use crate::parallel_fetcher::{ParallelFetcher, ParallelFetcherArgs};
use crate::pbs_client;
use crate::remote_tasks::{
    ROTATE_AFTER, history_days,
    task_cache::{
        GetTasks, NodeFetchSuccessMap, State, TaskCache, TaskCacheItem, WritableTaskCache,
    },
};
use crate::remote_updates::same_remote;
use crate::{api, context};

use super::migrations::MIGRATION_WORKERS;

/// Interval in seconds at which to fetch the newest tasks from remotes (if there is no tracked
/// task for this remote).
const TASK_FETCH_INTERVAL: Duration = Duration::from_secs(600);

/// Interval in seconds at which we poll active tasks. This only really affects 'foreign' (as in,
/// not started by PDM) tasks. Tasks which were started by PDM are always 'tracked' and therefore
/// polled at the interval set in [`POLL_INTERVAL`].
const POLL_ACTIVE_INTERVAL: Duration = Duration::from_secs(30);

const MIGRATION_DISCOVERY_INTERVAL: Duration = Duration::from_secs(20);

/// Interval at which to check for task cache rotation.
const CHECK_ROTATE_INTERVAL: Duration = Duration::from_secs(3600);

/// Interval at which the task cache journal should be applied.
///
/// Choosing a value here is a trade-off between performance and avoiding unnecessary writes.
/// Letting the journal grow large avoids writes, but since the journal is not sorted, accessing
/// it will be slower than the task archive itself, as the entire journal must be loaded into
/// memory and then sorted by task starttime. Applying the journal more often might
/// lead to more writes, but should yield better performance.
const APPLY_JOURNAL_INTERVAL: Duration = Duration::from_secs(3600);

/// Maximum number of concurrent connections per remote.
const CONNECTIONS_PER_PVE_REMOTE: usize = 5;

/// Maximum number of total concurrent connections.
const MAX_CONNECTIONS: usize = 20;

/// Maximum number of tasks to fetch from a single remote in one API call.
const MAX_TASKS_TO_FETCH: u64 = 5000;

/// Time after which a tracked or active task whose status cannot be polled is dropped.
const DROP_UNPOLLABLE_TASK_AFTER: Duration = Duration::from_secs(300);

/// Bounds the refreshes of the updates of nodes whose package index was updated, as the nodes of
/// many remotes may update it at about the same time every day.
static UPDATE_REFRESHES: Semaphore = Semaphore::const_new(5);

static IN_FLIGHT_REMOTE_REFRESHES: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct InFlightRefreshGuard<'a> {
    set: &'a Mutex<HashSet<String>>,
    remote: String,
}

impl<'a> InFlightRefreshGuard<'a> {
    fn try_acquire(set: &'a Mutex<HashSet<String>>, remote: &str) -> Option<Self> {
        let mut guard = set.lock().unwrap();
        if guard.insert(remote.to_string()) {
            Some(Self {
                set,
                remote: remote.to_string(),
            })
        } else {
            None
        }
    }
}

impl Drop for InFlightRefreshGuard<'_> {
    fn drop(&mut self) {
        self.set.lock().unwrap().remove(&self.remote);
    }
}

/// Refresh `upid`'s remote task cache in the background if `upid` is still recorded as active.
pub fn refresh_remote_if_task_active(upid: RemoteUpid) {
    tokio::spawn(async move {
        let target = upid.clone();
        let is_active = tokio::task::spawn_blocking(move || -> Result<bool, Error> {
            Ok(super::get_cache()
                .read()?
                .get_tasks(GetTasks::Active)?
                .any(|task| task.upid == target))
        })
        .await;
        let Ok(Ok(true)) = is_active else {
            return;
        };

        let remote_id = upid.remote().to_string();
        let Some(_guard) =
            InFlightRefreshGuard::try_acquire(&IN_FLIGHT_REMOTE_REFRESHES, &remote_id)
        else {
            return;
        };

        let remote = match tokio::task::spawn_blocking(pdm_config::remotes::config).await {
            Ok(Ok((config, _))) => match config.get(&remote_id) {
                Some(remote) if !remote.is_disabled() => remote.clone(),
                _ => return,
            },
            Ok(Err(err)) => {
                log::warn!(
                    "could not load remotes to refresh task cache for '{remote_id}': {err:#}"
                );
                return;
            }
            Err(err) => {
                log::warn!("could not join config task for '{remote_id}': {err}");
                return;
            }
        };

        if let Err(err) = refresh_taskcache(vec![remote]).await {
            log::debug!(
                "could not refresh task cache for '{remote_id}' after task '{upid}' ended: \
                 {err:#}"
            );
        }
    });
}

/// (Ephemeral) Remote task fetching task state.
pub struct TaskState {
    /// Time at which we last checked for archive rotation.
    last_rotate_check: Instant,
    /// Time at which we fetch tasks the last time.
    last_fetch: Instant,
    /// Time at which we last applied the journal.
    last_journal_apply: Instant,
    /// Time at which we polled active tasks. This is done to ensure that
    /// active tasks are never stuck in the 'active' state
    last_active_poll: Instant,
    /// Time of the first failed status poll of tasks whose status could not be polled since.
    poll_failing_since: HashMap<RemoteUpid, Instant>,
}

impl TaskState {
    /// Reset the task archive rotation timestamp.
    fn reset_rotate_check(&mut self) {
        self.last_rotate_check = Instant::now();
    }

    /// Reset the task fetch timestamp.
    fn reset_fetch(&mut self) {
        self.last_fetch = Instant::now();
    }

    /// Reset the journal apply timestamp.
    fn reset_journal_apply(&mut self) {
        self.last_journal_apply = Instant::now();
    }

    /// Reset the journal apply timestamp.
    fn reset_active_poll(&mut self) {
        self.last_active_poll = Instant::now();
    }

    /// Should we check for archive rotation?
    fn is_due_for_rotate_check(&self) -> bool {
        Instant::now().duration_since(self.last_rotate_check) > CHECK_ROTATE_INTERVAL
    }

    /// Should we fetch tasks?
    fn is_due_for_fetch(&self) -> bool {
        Instant::now().duration_since(self.last_fetch) > TASK_FETCH_INTERVAL
    }

    /// Should we apply the task archive's journal?
    fn is_due_for_journal_apply(&self) -> bool {
        Instant::now().duration_since(self.last_journal_apply) > APPLY_JOURNAL_INTERVAL
    }

    /// Should we poll active tasks?
    fn is_due_for_active_poll(&self) -> bool {
        Instant::now().duration_since(self.last_active_poll) > POLL_ACTIVE_INTERVAL
    }

    /// Remove failed status polls from the results, so that the task is kept, unless polling it
    /// has failed for [`DROP_UNPOLLABLE_TASK_AFTER`].
    ///
    /// A failed poll is often transient, for example a timeout, and dropping the task right away
    /// would hide it from the running tasks until the next regular fetch. Tasks that are gone on
    /// the remote must still be dropped eventually, or they would stay active forever.
    fn filter_poll_errors(&mut self, poll_results: &mut HashMap<RemoteUpid, PollResult>) {
        let now = Instant::now();

        poll_results.retain(|upid, result| {
            let PollResult::RequestError(err) = result else {
                self.poll_failing_since.remove(upid);
                return true;
            };

            // Report a failure once when it starts, not on every poll until the task is dropped.
            let level = if self.poll_failing_since.contains_key(upid) {
                log::Level::Debug
            } else {
                log::Level::Error
            };
            log::log!(
                level,
                "could not get status of task '{upid}' from remote '{}': {err}",
                upid.remote()
            );

            let failing_since = *self.poll_failing_since.entry(upid.clone()).or_insert(now);
            if now.duration_since(failing_since) < DROP_UNPOLLABLE_TASK_AFTER {
                return false;
            }

            log::warn!(
                "dropping task '{upid}', its status could not be polled for {} seconds",
                DROP_UNPOLLABLE_TASK_AFTER.as_secs()
            );
            self.poll_failing_since.remove(upid);
            true
        });
    }
}

impl Default for TaskState {
    fn default() -> Self {
        let now = Instant::now();

        Self {
            last_rotate_check: now - CHECK_ROTATE_INTERVAL,
            last_fetch: now - TASK_FETCH_INTERVAL,
            last_journal_apply: now - APPLY_JOURNAL_INTERVAL,
            last_active_poll: now - POLL_ACTIVE_INTERVAL,
            poll_failing_since: HashMap::new(),
        }
    }
}

/// Handle a single timer tick.
/// Will handle archive file rotation, polling of tracked tasks and fetching or remote tasks.
pub async fn handle_timer_tick(task_state: &mut TaskState) -> Result<(), Error> {
    let cache = super::get_cache();

    // Maintenance failures must not keep tasks from being polled and fetched, and are only retried
    // at their regular interval, as retrying them on every tick would mostly repeat the error.
    if task_state.is_due_for_rotate_check() {
        log::debug!("checking if remote task archive should be rotated");
        match rotate_cache(cache).await {
            Ok(true) => {
                log::info!("rotated remote task archive");

                // rotation always applies the journal as well
                task_state.reset_journal_apply();
            }
            Ok(false) => {}
            Err(err) => log::error!("could not rotate remote task archive: {err:#}"),
        }

        task_state.reset_rotate_check();
    }

    if task_state.is_due_for_journal_apply() {
        if let Err(err) = apply_journal(cache).await {
            log::error!("could not apply remote task journal: {err:#}");
        }
        task_state.reset_journal_apply();
    }

    let (remote_config, _) = tokio::task::spawn_blocking(pdm_config::remotes::config).await??;

    let total_connections_semaphore = Arc::new(Semaphore::new(MAX_CONNECTIONS));

    let cache_state = cache.read_state();

    let mut poll_results = if task_state.is_due_for_active_poll() {
        let mut tasks_to_poll: HashSet<RemoteUpid> =
            HashSet::from_iter(cache_state.tracked_tasks().cloned());

        let active_tasks = get_active_tasks(cache).await?;
        tasks_to_poll.extend(active_tasks.into_iter());

        // Forget failed polls of tasks that are neither tracked nor active anymore.
        task_state
            .poll_failing_since
            .retain(|upid, _| tasks_to_poll.contains(upid));

        let poll_results = poll_tracked_tasks(
            &remote_config,
            tasks_to_poll.iter(),
            Arc::clone(&total_connections_semaphore),
        )
        .await?;

        task_state.reset_active_poll();

        poll_results
    } else {
        poll_tracked_tasks(
            &remote_config,
            cache_state.tracked_tasks(),
            Arc::clone(&total_connections_semaphore),
        )
        .await?
    };
    task_state.filter_poll_errors(&mut poll_results);

    // The finished apt updates of PVE nodes are found in the cluster task list, wherever they were
    // started.
    for remote in finished_pbs_apt_updates(&poll_results) {
        if let Some(remote) = remote_config.get(remote) {
            refresh_updates(remote, ["localhost".to_string()]);
        }
    }

    // Get a list of remotes that we should poll in this cycle.
    let remotes = if task_state.is_due_for_fetch() {
        task_state.reset_fetch();
        get_all_remotes(&remote_config)
    } else {
        get_remotes_with_finished_tasks(&remote_config, &poll_results)
    };

    let (all_tasks, update_state_for_remote) =
        fetch_remotes(remotes.clone(), Arc::new(cache_state)).await;

    if needs_cache_update(&all_tasks, &poll_results) {
        update_task_cache(all_tasks, update_state_for_remote, remotes, poll_results).await?;
    }

    Ok(())
}

/// Whether there are fetched tasks to store, or polled tasks to stop polling. A finished task is
/// dropped even if its remote's task list could not be fetched, so each finished task is acted on
/// once; the next regular fetch adds it to the archive.
fn needs_cache_update(
    tasks: &[TaskCacheItem],
    poll_results: &HashMap<RemoteUpid, PollResult>,
) -> bool {
    !tasks.is_empty()
        || poll_results.values().any(|result| {
            matches!(
                result,
                PollResult::Finished | PollResult::RemoteGone | PollResult::RequestError(_)
            )
        })
}

/// Discover migrations and finished apt updates independently of tracked-task polling and regular
/// archive collection.
pub async fn discover_cluster_tasks() {
    let mut interval = tokio::time::interval(MIGRATION_DISCOVERY_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut jobs = FuturesUnordered::new();
    let mut remotes = HashMap::<String, (Remote, Option<ListedTasks>)>::new();
    loop {
        tokio::select! {
            _ = interval.tick() => {
                let config = tokio::task::spawn_blocking(pdm_config::remotes::config).await;
                let config = config.map_err(Error::from).and_then(|result| result);
                let (config, _) = match config {
                    Ok(config) => config,
                    Err(err) => {
                        log::error!("could not load remotes for migration discovery: {err:#}");
                        continue;
                    }
                };
                let polled = |remote: &Remote| remote.ty == RemoteType::Pve && !remote.is_disabled();
                remotes.retain(|id, (_, seen)| seen.is_none() || config.get(id).is_some_and(polled));
                for (_, remote) in config.iter().filter(|(_, remote)| polled(remote)) {
                    let (previous, seen) = remotes.entry(remote.id.clone())
                        .or_insert_with(|| (remote.clone(), Some(ListedTasks::default())));
                    // An in-flight refresh owns its last accepted snapshot until publication ends.
                    let Some(mut seen) = seen.take() else { continue };
                    if previous != remote {
                        // The finished apt updates still apply if only other settings changed.
                        if !same_remote(previous, remote) {
                            seen.apt_updates = None;
                        }
                        *previous = remote.clone();
                        seen.migrations.clear();
                    }
                    jobs.push(discover_remote_tasks(remote.clone(), seen));
                }
            }
            Some((id, seen)) = jobs.next(), if !jobs.is_empty() => {
                let (_, previous) = remotes.get_mut(&id).unwrap();
                *previous = Some(seen);
            }
        }
    }
}

/// The tasks of interest in the last cluster task list of a remote.
#[derive(Default)]
struct ListedTasks {
    /// Running migrations, once published to the task cache.
    migrations: HashSet<String>,
    /// Finished apt updates, `None` before the first list.
    apt_updates: Option<HashSet<String>>,
}

async fn discover_remote_tasks(remote: Remote, mut seen: ListedTasks) -> (String, ListedTasks) {
    let result = async {
        // MultiClient bounds each endpoint attempt and can fail over before the next refresh.
        let tasks = connection::make_pve_client(&remote)?
            .cluster_tasks()
            .await?;
        refresh_updates(&remote, new_apt_updates(&mut seen.apt_updates, &tasks));
        accept_migrations(&remote.id, &mut seen.migrations, tasks, async |tasks| {
            update_task_cache(
                tasks,
                Default::default(),
                vec![remote.clone()],
                HashMap::new(),
            )
            .await
        })
        .await
    }
    .await;
    if let Err(err) = result {
        log::debug!("could not discover migrations on '{}': {err:#}", remote.id);
    }
    (remote.id, seen)
}

async fn accept_migrations(
    remote: &str,
    seen: &mut HashSet<String>,
    tasks: Vec<ClusterTask>,
    publish: impl AsyncFnOnce(Vec<TaskCacheItem>) -> Result<bool, Error>,
) -> Result<(), Error> {
    let mut running = HashSet::new();
    let mut new_tasks = Vec::new();
    for task in tasks {
        if task.endtime.is_some()
            || !MIGRATION_WORKERS
                .iter()
                .any(|(worker, _)| *worker == task.ty)
        {
            continue;
        }
        if running.insert(task.upid.clone()) && !seen.contains(&task.upid) {
            new_tasks.push(TaskCacheItem {
                upid: RemoteUpid::new(remote.to_string(), RemoteType::Pve, task.upid),
                starttime: task.starttime,
                status: None,
                endtime: None,
                migration_target: None,
            });
        }
    }
    if new_tasks.is_empty() || publish(new_tasks).await? {
        *seen = running;
    }
    Ok(())
}

/// Return the nodes with an apt update that finished since the `previous` list, and remember the
/// finished apt updates of `tasks` for the next one.
///
/// The first list only records them: finished tasks stay listed for long, so it would refresh most
/// nodes right when the regular refresh on startup does.
fn new_apt_updates(
    previous: &mut Option<HashSet<String>>,
    tasks: &[ClusterTask],
) -> HashSet<String> {
    let finished: Vec<&ClusterTask> = tasks
        .iter()
        .filter(|task| task.ty == "aptupdate" && task.endtime.is_some())
        .collect();
    let nodes = match previous {
        Some(previous) => finished
            .iter()
            .filter(|task| !previous.contains(&task.upid))
            .map(|task| task.node.clone())
            .collect(),
        None => HashSet::new(),
    };
    *previous = Some(finished.into_iter().map(|task| task.upid.clone()).collect());
    nodes
}

/// Return the PBS remotes with an apt update that was polled as finished, for example one that was
/// started from here.
fn finished_pbs_apt_updates(poll_results: &HashMap<RemoteUpid, PollResult>) -> HashSet<&str> {
    poll_results
        .iter()
        .filter(|(upid, result)| {
            **result == PollResult::Finished
                && matches!(
                    upid.native_upid(),
                    Ok(NativeUpid::PbsUpid(native)) if native.worker_type == "aptupdate"
                )
        })
        .map(|(upid, _)| upid.remote())
        .collect()
}

/// Refresh the cached updates of nodes whose package index was updated, which the regular refresh
/// only sees hours later.
fn refresh_updates(remote: &Remote, nodes: impl IntoIterator<Item = String>) {
    for node in nodes {
        let remote = remote.clone();
        tokio::spawn(async move {
            let _permit = UPDATE_REFRESHES.acquire().await;
            // The remote may have been removed, disabled or repointed while this waited.
            let config = tokio::task::spawn_blocking(pdm_config::remotes::config).await;
            let remote = match config.map_err(Error::from).and_then(|result| result) {
                Ok((config, _)) => match config.get(&remote.id) {
                    Some(current) if !current.is_disabled() && same_remote(current, &remote) => {
                        current.clone()
                    }
                    _ => return,
                },
                Err(err) => {
                    log::error!("could not load remotes to refresh their updates: {err:#}");
                    return;
                }
            };
            let id = remote.id.clone();
            if let Err(err) =
                crate::remote_updates::list_available_updates(remote, node.clone()).await
            {
                log::warn!(
                    "could not refresh the updates of node '{node}' of remote '{id}': {}",
                    crate::remote_error::describe_error(&err)
                );
            }
        });
    }
}

/// Manually trigger task collection from a list of remotes.
pub async fn refresh_taskcache(remotes: Vec<Remote>) -> Result<(), Error> {
    let cache = super::get_cache();
    let cache_state = cache.read_state();

    let (all_tasks, update_state_for_remote) =
        fetch_remotes(remotes.clone(), Arc::new(cache_state)).await;

    if !all_tasks.is_empty() {
        update_task_cache(all_tasks, update_state_for_remote, remotes, HashMap::new()).await?;
    }

    Ok(())
}

/// Initialize the remote task cache with initial archive files, in case there are not
/// any archive files yet.
///
/// This allows us to immediately backfill remote task history when setting up a new PDM instance
/// without any prior task archive rotation.
pub async fn init_cache() -> Result<(), Error> {
    tokio::task::spawn_blocking(|| {
        let max_files = history_days_or_default();
        let cache = super::get_cache();
        cache.write()?.init(
            align_timestamp(proxmox_time::epoch_i64(), ROTATE_AFTER as i64),
            max_files,
        )?;
        Ok(())
    })
    .await?
}

/// Fetch tasks from a list of remotes.
///
/// Returns a list of tasks and a map that shows whether we want to update the
/// cutoff timestamp in the statefile. We don't want to update the cutoff if
/// the connection to one remote failed or if we could not reach all remotes in a cluster.
async fn fetch_remotes(
    remotes: Vec<Remote>,
    cache_state: Arc<State>,
) -> (Vec<TaskCacheItem>, NodeFetchSuccessMap) {
    // Offline nodes are not marked as successfully fetched, so their cutoff stays and their tasks
    // are fetched once they are back online.
    let fetcher = ParallelFetcher::builder(context::pdm_application(), cache_state)
        .max_connections(MAX_CONNECTIONS)
        .max_connections_per_remote(CONNECTIONS_PER_PVE_REMOTE)
        .skip_offline_nodes(true)
        .build();

    let fetch_response = fetcher
        .do_for_all_remote_nodes(remotes.into_iter(), fetch_tasks_from_single_node)
        .await;

    let mut all_tasks = Vec::new();
    let mut node_success_map = NodeFetchSuccessMap::default();

    for remote_response in fetch_response {
        let (remote, node_responses) = remote_response.into_remote_and_nodes();

        match node_responses {
            Ok(node_responses) => {
                for node_response in node_responses {
                    let node_name = node_response.node_name().to_string();

                    match node_response.into_data() {
                        Ok(data) => {
                            all_tasks.extend(data);
                            node_success_map.set_node_success(remote.clone(), node_name);
                        }
                        Err(err) => {
                            log::error!(
                                "could not fetch tasks from remote '{remote}', node {node_name}: {}",
                                crate::remote_error::describe_error(&err)
                            );
                        }
                    }
                }
            }
            Err(err) => {
                log::error!(
                    "could not fetch tasks from remote '{remote}': {}",
                    crate::remote_error::describe_error(&err)
                );
            }
        }
    }

    (all_tasks, node_success_map)
}

async fn fetch_tasks_from_single_node(
    args: ParallelFetcherArgs<Arc<State>>,
) -> Result<Vec<TaskCacheItem>, Error> {
    let since = args
        .context()
        .cutoff_timestamp(args.remote().id.as_str(), args.node())
        .unwrap_or_else(|| {
            proxmox_time::epoch_i64() - (history_days_or_default() as u64 * ROTATE_AFTER) as i64
        });

    match args.remote().ty {
        RemoteType::Pve => {
            let params = pve_api_types::ListTasks {
                source: Some(pve_api_types::ListTasksSource::All),
                since: Some(since),
                // If `limit` is not provided, we only receive 50 tasks
                limit: Some(MAX_TASKS_TO_FETCH),
                ..Default::default()
            };

            let client = connection::make_pve_client(args.remote())?;

            let task_list = client
                .get_task_list(args.node(), params)
                .await?
                .into_iter()
                .map(|task| map_pve_task(task, args.remote().id.clone()))
                .collect();

            Ok(task_list)
        }
        RemoteType::Pbs => {
            let params = pbs_client::ListTasks {
                since: Some(since),
                // If `limit` is not provided, we only receive 50 tasks
                limit: Some(MAX_TASKS_TO_FETCH),
            };

            let client = connection::make_pbs_client(args.remote())?;

            let task_list = client
                .get_task_list(params)
                .await?
                .into_iter()
                .map(|task| map_pbs_task(task, args.remote().id.clone()))
                .collect();

            Ok(task_list)
        }
    }
}

/// Return all enabled remotes from the given config.
fn get_all_remotes(remote_config: &SectionConfigData<Remote>) -> Vec<Remote> {
    remote_config
        .into_iter()
        .map(|(_, remote)| remote)
        .filter(|remote| !remote.is_disabled())
        .cloned()
        .collect()
}

/// Return all remotes that correspond to a list of finished tasks.
fn get_remotes_with_finished_tasks(
    remote_config: &SectionConfigData<Remote>,
    poll_results: &HashMap<RemoteUpid, PollResult>,
) -> Vec<Remote> {
    let remotes_with_finished_tasks: HashSet<&str> = poll_results
        .iter()
        .filter_map(|(upid, status)| (*status == PollResult::Finished).then_some(upid.remote()))
        .collect();

    remote_config
        .into_iter()
        .filter_map(|(name, remote)| {
            (!remote.is_disabled() && remotes_with_finished_tasks.contains(&name)).then_some(remote)
        })
        .cloned()
        .collect()
}

/// Get the configured history for uses that only add files or fetch tasks, falling back to the
/// default if the node config cannot be read.
fn history_days_or_default() -> u32 {
    history_days().unwrap_or_else(|err| {
        log::error!("could not read node config, using the default remote task history - {err:#}");
        REMOTE_TASK_MAX_DAYS_DEFAULT
    })
}

/// Rotate the task cache if necessary, and drop the archive files beyond the configured history.
///
/// Returns Ok(true) the cache's files were rotated.
async fn rotate_cache(cache: &'static TaskCache) -> Result<bool, Error> {
    tokio::task::spawn_blocking(move || {
        let history_days = history_days();
        rotate_archive(&cache.write()?, history_days)
    })
    .await?
}

/// Rotate the task archive and drop the archive files beyond `history_days`.
///
/// If the configured history is unknown, no files are dropped, as the default could be shorter
/// than the configured history and dropped files are not fetched again.
fn rotate_archive(
    cache: &WritableTaskCache,
    history_days: Result<u32, Error>,
) -> Result<bool, Error> {
    let max_files = history_days
        .inspect_err(|err| {
            log::error!(
                "could not read node config, keeping all remote task archive files - {err:#}"
            )
        })
        .ok();

    cache.rotate(
        align_timestamp(proxmox_time::epoch_i64(), ROTATE_AFTER as i64),
        max_files,
    )
}

/// Apply the task cache journal.
async fn apply_journal(cache: &'static TaskCache) -> Result<(), Error> {
    tokio::task::spawn_blocking(move || cache.write()?.apply_journal()).await?
}

/// Get a list of active tasks.
async fn get_active_tasks(cache: &'static TaskCache) -> Result<Vec<RemoteUpid>, Error> {
    tokio::task::spawn_blocking(move || {
        let tasks: Vec<RemoteUpid> = cache
            .read()?
            .get_tasks(GetTasks::Active)?
            .map(|t| t.upid)
            .collect();

        Ok::<Vec<RemoteUpid>, Error>(tasks)
    })
    .await?
}

#[derive(PartialEq, Debug)]
/// Outcome from polling a tracked task.
enum PollResult {
    /// Tasks is still running.
    Running,
    /// Task is finished, poll remote tasks to get final status/endtime.
    Finished,
    /// Status could not be polled. Dropped from the active file once this persists, see
    /// [`TaskState::filter_poll_errors`].
    RequestError(String),
    /// Remote does not exist any more -> remove immediately from tracked task list.
    RemoteGone,
}

/// Poll all tracked tasks.
async fn poll_tracked_tasks(
    remote_config: &SectionConfigData<Remote>,
    tracked_tasks: impl Iterator<Item = &RemoteUpid>,
    total_connections_semaphore: Arc<Semaphore>,
) -> Result<HashMap<RemoteUpid, PollResult>, Error> {
    let mut join_set = JoinSet::new();

    for task in tracked_tasks.cloned() {
        let remote = remote_config.get(task.remote());
        if remote.is_some_and(|remote| remote.is_disabled()) {
            continue;
        }

        let permit = Arc::clone(&total_connections_semaphore)
            .acquire_owned()
            .await
            .unwrap();

        let remote = remote.cloned();

        join_set.spawn(async move {
            // Move permit into this async block.
            let _permit = permit;

            match remote {
                Some(remote) => poll_single_tracked_task(remote, task).await,
                None => {
                    log::info!(
                        "remote {} does not exist any more, dropping tracked task",
                        task.remote()
                    );
                    (task, PollResult::RemoteGone)
                }
            }
        });
    }

    let mut results = HashMap::new();
    while let Some(task_result) = join_set.join_next().await {
        let (upid, result) = task_result?;
        results.insert(upid, result);
    }

    Ok(results)
}

/// Poll a single tracked task.
async fn poll_single_tracked_task(remote: Remote, task: RemoteUpid) -> (RemoteUpid, PollResult) {
    match remote.ty {
        RemoteType::Pve => {
            log::debug!("polling tracked task {}", task);

            let status = match api::pve::tasks::get_task_status(
                remote.id.clone(),
                task.clone(),
                false,
            )
            .await
            {
                Ok(status) => status,
                Err(err) => {
                    let err = crate::remote_error::describe_error(&err);
                    return (task, PollResult::RequestError(err));
                }
            };

            let result = if status.exitstatus.is_some() {
                PollResult::Finished
            } else {
                PollResult::Running
            };

            (task, result)
        }
        RemoteType::Pbs => {
            let status = match api::pbs::tasks::get_task_status(
                remote.id.clone(),
                task.clone(),
                false,
            )
            .await
            {
                Ok(status) => status,
                Err(err) => {
                    let err = crate::remote_error::describe_error(&err);
                    return (task, PollResult::RequestError(err));
                }
            };

            let result = if status.exitstatus.is_some() {
                PollResult::Finished
            } else {
                PollResult::Running
            };

            (task, result)
        }
    }
}

/// Map a `pve_api_types::ListTasksResponse` to `TaskCacheItem`
fn map_pve_task(task: pve_api_types::ListTasksResponse, remote: String) -> TaskCacheItem {
    let remote_upid = RemoteUpid::new(remote, RemoteType::Pve, task.upid);

    // This is to align the PVE tasks to PBS and PDM tasks
    let status = match task.status {
        Some(ref s) if s == "RUNNING" => None,
        other => other,
    };

    TaskCacheItem {
        upid: remote_upid,
        starttime: task.starttime,
        endtime: task.endtime,
        status: status,
        migration_target: None,
    }
}

/// Map a `pbs_api_types::TaskListItem` to `TaskCacheItem`
fn map_pbs_task(task: pbs_api_types::TaskListItem, remote: String) -> TaskCacheItem {
    let remote_upid = RemoteUpid::new(remote, RemoteType::Pbs, task.upid);

    TaskCacheItem {
        upid: remote_upid,
        starttime: task.starttime,
        endtime: task.endtime,
        status: task.status,
        migration_target: None,
    }
}

/// Update the cache and report whether any fetched tasks were accepted.
async fn update_task_cache(
    mut new_tasks: Vec<TaskCacheItem>,
    mut update_state_for_remote: NodeFetchSuccessMap,
    fetched_remotes: Vec<Remote>,
    poll_results: HashMap<RemoteUpid, PollResult>,
) -> Result<bool, Error> {
    tokio::task::spawn_blocking(move || {
        let drop_tracked = poll_results
            .into_iter()
            .filter_map(|(upid, result)| match result {
                PollResult::Running => None,
                PollResult::Finished | PollResult::RequestError(_) | PollResult::RemoteGone => {
                    Some(upid)
                }
            })
            .collect();

        let cache = super::get_cache().write()?;

        // Removing a remote saves the remotes config before it drops the remote's task state
        // under the cache lock, so this check keeps a fetch that overlapped the removal from
        // restoring that state.
        let (remote_config, _) = pdm_config::remotes::config()?;
        discard_outdated_results(
            &fetched_remotes,
            &remote_config,
            &mut new_tasks,
            &mut update_state_for_remote,
        );

        let accepted = !new_tasks.is_empty();
        cache.update(new_tasks, &update_state_for_remote, drop_tracked)?;
        Ok(accepted)
    })
    .await?
}

/// Drop the fetched tasks and node results of remotes whose config entry changed since the fetch,
/// as they were removed, possibly replaced by another remote with the same ID. An entry that was
/// removed and added again unchanged during the fetch counts as the same remote.
fn discard_outdated_results(
    fetched_remotes: &[Remote],
    remote_config: &SectionConfigData<Remote>,
    tasks: &mut Vec<TaskCacheItem>,
    node_success_map: &mut NodeFetchSuccessMap,
) {
    for remote in fetched_remotes {
        if remote_config.get(&remote.id) != Some(remote) {
            tasks.retain(|task| task.upid.remote() != remote.id);
            node_success_map.remove_remote(&remote.id);
        }
    }
}

/// Align a UNIX timestamp to the specified interval.
fn align_timestamp(now: i64, interval: i64) -> i64 {
    now - (now.rem_euclid(interval))
}

#[cfg(test)]
mod tests {
    use anyhow::format_err;

    use proxmox_section_config::typed::ApiSectionDataEntry;
    use proxmox_sys::fs::CreateOptions;

    use super::*;

    fn running_task(remote: &str) -> TaskCacheItem {
        TaskCacheItem {
            upid: format!("{remote}!UPID:pve:00039E4D:002638B8:000003E8:stopall::root@pam:")
                .parse()
                .unwrap(),
            starttime: 1000,
            status: None,
            endtime: None,
            migration_target: None,
        }
    }

    #[test]
    fn fetch_overlapping_a_removal_does_not_restore_state() -> Result<(), Error> {
        let remotes = Remote::parse_section_config(
            "remotes.cfg",
            "pve: removed\n\tauthid root@pam!pdm\n\tnodes old.example\n\ttoken -\n\n\
             pve: other\n\tauthid root@pam!pdm\n\tnodes other.example\n\ttoken -\n",
        )?;
        let fetched: Vec<Remote> = get_all_remotes(&remotes);

        let mut readded = remotes.clone();
        readded.get_mut("removed").unwrap().nodes = vec!["new.example".parse()?];
        let mut removed = remotes.clone();
        removed.remove("removed");

        for current in [removed, readded] {
            let dir = tempfile::tempdir()?;
            let cache = TaskCache::new(dir.path(), CreateOptions::new(), 1, 0, 10000);
            let cache = cache.write()?;

            let mut tasks = vec![running_task("removed"), running_task("other")];
            let mut node_success_map = NodeFetchSuccessMap::default();
            node_success_map.set_node_success("removed".to_string(), "pve".to_string());
            node_success_map.set_node_success("other".to_string(), "pve".to_string());

            // The fetch started before the remote was removed and is stored afterwards.
            cache.remove_remote("removed")?;
            discard_outdated_results(&fetched, &current, &mut tasks, &mut node_success_map);
            cache.update(tasks, &node_success_map, HashSet::new())?;

            let state = cache.read_state();
            assert_eq!(state.cutoff_timestamp("removed", "pve"), None);
            assert_eq!(state.cutoff_timestamp("other", "pve"), Some(1000));
            let active: Vec<String> = cache
                .get_tasks(GetTasks::Active)?
                .map(|task| task.upid.remote().to_string())
                .collect();
            assert_eq!(active, ["other"]);
        }

        Ok(())
    }

    #[tokio::test]
    async fn cluster_task_snapshot_is_acknowledged_only_after_publication() -> Result<(), Error> {
        let running = "UPID:pve:00039E4D:002638B8:000003E8:qmigrate:100:root@pam:";
        let snapshot = || {
            [
                (running, "qmigrate", None),
                (
                    "UPID:pve:00039E4E:002638B8:000003E8:vzmigrate:101:root@pam:",
                    "vzmigrate",
                    Some(1010),
                ),
                (
                    "UPID:pve:00039E4F:002638B8:000003E8:vzdump::root@pam:",
                    "vzdump",
                    None,
                ),
            ]
            .into_iter()
            .map(|(upid, ty, endtime)| ClusterTask {
                upid: upid.into(),
                ty: ty.into(),
                endtime,
                node: "pve".into(),
                id: "100".into(),
                starttime: 1000,
                pid: None,
                status: None,
                tokenid: None,
                user: "root@pam".into(),
            })
            .collect()
        };
        let mut seen = HashSet::new();
        let validate = |tasks: Vec<TaskCacheItem>| {
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].upid.upid(), running);
        };
        let failed = accept_migrations("remote", &mut seen, snapshot(), async |tasks| {
            validate(tasks);
            Err(anyhow::format_err!("cache write failed"))
        })
        .await;
        assert!(failed.is_err());
        assert!(seen.is_empty());
        accept_migrations("remote", &mut seen, snapshot(), async |tasks| {
            validate(tasks);
            Ok(false)
        })
        .await?;
        assert!(seen.is_empty());
        accept_migrations("remote", &mut seen, snapshot(), async |tasks| {
            validate(tasks);
            Ok(true)
        })
        .await?;
        assert_eq!(seen, HashSet::from([running.to_string()]));
        accept_migrations("remote", &mut seen, snapshot(), async |_| {
            panic!("an acknowledged snapshot should not publish again")
        })
        .await?;
        Ok(())
    }

    #[test]
    fn nodes_are_refreshed_once_per_new_finished_apt_update() {
        let task = |id: u32, node: &str, ty: &str, endtime: Option<i64>| ClusterTask {
            upid: format!("UPID:{node}:{id:08X}:002638B8:000003E8:{ty}::root@pam:"),
            ty: ty.into(),
            endtime,
            node: node.into(),
            id: String::new(),
            starttime: 1000,
            pid: None,
            status: None,
            tokenid: None,
            user: "root@pam".into(),
        };
        let nodes = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();

        let old = || task(1, "a", "aptupdate", Some(1010));
        let mut previous = None;
        assert_eq!(new_apt_updates(&mut previous, &[old()]), nodes(&[]));
        assert_eq!(new_apt_updates(&mut previous, &[old()]), nodes(&[]));

        let tasks = [
            old(),
            task(3, "a", "aptupdate", Some(1020)),
            task(4, "a", "aptupdate", Some(1030)),
            task(5, "c", "aptupdate", Some(1030)),
            task(6, "d", "vzdump", Some(1030)),
            task(2, "b", "aptupdate", None),
        ];
        assert_eq!(new_apt_updates(&mut previous, &tasks), nodes(&["a", "c"]));
        assert_eq!(new_apt_updates(&mut previous, &tasks), nodes(&[]));

        let finished = task(2, "b", "aptupdate", Some(1040));
        assert_eq!(new_apt_updates(&mut previous, &[finished]), nodes(&["b"]));
    }

    #[test]
    fn finished_apt_updates_of_pbs_remotes() {
        let upid = |remote: &str, ty, upid: &str| RemoteUpid::new(remote.into(), ty, upid.into());
        let pbs = |worker: &str| {
            format!("UPID:pbs:000004D2:0000162E:00000000:6AFD86C0:{worker}::root@pam:")
        };
        let poll_results = HashMap::from([
            (
                upid("done", RemoteType::Pbs, &pbs("aptupdate")),
                PollResult::Finished,
            ),
            (
                upid("running", RemoteType::Pbs, &pbs("aptupdate")),
                PollResult::Running,
            ),
            (
                upid("other", RemoteType::Pbs, &pbs("garbage_collection")),
                PollResult::Finished,
            ),
            (
                upid(
                    "pve",
                    RemoteType::Pve,
                    "UPID:pve:00039E4D:002638B8:000003E8:aptupdate::root@pam:",
                ),
                PollResult::Finished,
            ),
        ]);
        assert_eq!(
            finished_pbs_apt_updates(&poll_results),
            HashSet::from(["done"])
        );
    }

    #[test]
    fn finished_tasks_are_polled_once() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let cache = TaskCache::new(dir.path(), CreateOptions::new(), 1, 0, 10000);
        let cache = cache.write()?;
        let upid: RemoteUpid =
            "pbs!UPID:pbs:000004D2:0000162E:00000000:6AFD86C0:aptupdate::root@pam:".parse()?;
        cache.add_tracked_task(TaskCacheItem {
            upid: upid.clone(),
            starttime: 0x6AFD86C0,
            status: None,
            endtime: None,
            migration_target: None,
        })?;

        let tracked: Vec<RemoteUpid> = cache.read_state().tracked_tasks().cloned().collect();
        assert_eq!(tracked, std::slice::from_ref(&upid));
        let poll_results = HashMap::from([(upid.clone(), PollResult::Finished)]);
        assert_eq!(
            finished_pbs_apt_updates(&poll_results),
            HashSet::from(["pbs"])
        );

        // The task list of the remote could not be fetched, the finished task is dropped anyway.
        assert!(needs_cache_update(&[], &poll_results));
        cache.update(Vec::new(), &Default::default(), HashSet::from([upid]))?;
        assert_eq!(cache.read_state().tracked_tasks().count(), 0);
        assert_eq!(cache.get_tasks(GetTasks::Active)?.count(), 0);

        assert!(!needs_cache_update(&[], &HashMap::new()));
        Ok(())
    }

    #[test]
    fn unreadable_config_keeps_the_history() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let cache = TaskCache::new(dir.path(), CreateOptions::new(), 1, ROTATE_AFTER, 10000);
        let cache = cache.write()?;

        let archive_files = || {
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter(|entry| {
                    let name = entry.as_ref().unwrap().file_name();
                    name.to_string_lossy().starts_with("archive.")
                })
                .count()
        };

        let today = align_timestamp(proxmox_time::epoch_i64(), ROTATE_AFTER as i64);
        cache.init(today, 30)?;
        assert_eq!(archive_files(), 30);

        rotate_archive(&cache, Err(format_err!("invalid node config")))?;
        assert_eq!(archive_files(), 30);

        rotate_archive(&cache, Ok(7))?;
        assert_eq!(archive_files(), 7);

        Ok(())
    }

    #[test]
    fn test_align_timestamp() {
        assert_eq!(align_timestamp(1782898009, 24 * 3600), 1782864000);
    }

    #[test]
    fn test_filter_poll_errors() {
        let upid = |upid: &str| RemoteUpid::new("remote".into(), RemoteType::Pve, upid.into());
        let error = || PollResult::RequestError("connection error".into());
        let mut task_state = TaskState::default();

        let mut results = HashMap::from([(upid("a"), error()), (upid("b"), PollResult::Running)]);
        task_state.filter_poll_errors(&mut results);
        assert_eq!(results, HashMap::from([(upid("b"), PollResult::Running)]));

        // a successful poll resets the failure time
        let mut results = HashMap::from([(upid("a"), PollResult::Running)]);
        task_state.filter_poll_errors(&mut results);
        assert!(task_state.poll_failing_since.is_empty());

        let mut results = HashMap::from([(upid("a"), error())]);
        task_state.filter_poll_errors(&mut results);
        assert!(results.is_empty());

        *task_state.poll_failing_since.get_mut(&upid("a")).unwrap() -= DROP_UNPOLLABLE_TASK_AFTER;

        let mut results = HashMap::from([(upid("a"), error())]);
        task_state.filter_poll_errors(&mut results);
        assert_eq!(results, HashMap::from([(upid("a"), error())]));
        assert!(task_state.poll_failing_since.is_empty());
    }

    #[test]
    fn in_flight_refresh_guard_deduplicates_per_remote() {
        let set = Mutex::new(HashSet::new());

        let first_a = InFlightRefreshGuard::try_acquire(&set, "remote-a");
        assert!(first_a.is_some());
        assert!(InFlightRefreshGuard::try_acquire(&set, "remote-a").is_none());

        let first_b = InFlightRefreshGuard::try_acquire(&set, "remote-b");
        assert!(first_b.is_some());

        drop(first_a);
        assert!(InFlightRefreshGuard::try_acquire(&set, "remote-a").is_some());
    }
}
