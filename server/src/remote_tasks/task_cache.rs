//! Task cache implementation, based on rotating files.
use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, ErrorKind, Lines, Write},
    iter::Peekable,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context, Error};
use serde::{Deserialize, Serialize};
use zstd::Encoder;

use proxmox_sys::fs::CreateOptions;

use pdm_api_types::RemoteUpid;

/// Filename for the file containing running tasks.
const ACTIVE_FILENAME: &str = "active";
/// Filename prefix for archive files.
const ARCHIVE_FILENAME_PREFIX: &str = "archive.";
/// Filename for the state file.
const STATE_FILENAME: &str = "state";
/// Filename of the archive lockfile.
const LOCKFILE_FILENAME: &str = ".lock";
/// Write-ahead log.
const WAL_FILENAME: &str = "journal";

/// File name extension for zstd compressed archive files
const ZSTD_EXTENSION_WITH_DOT: &str = ".zst";

/// The destination recorded when PDM started a migration.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct MigrationTarget {
    /// The remote the guest is migrated to.
    pub remote: String,
    /// The node the guest is migrated to, if already known.
    pub node: Option<String>,
}

/// Item which can be put into the task cache.
#[derive(Clone, Debug, Serialize, Deserialize, Hash, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct TaskCacheItem {
    /// The task's UPID
    pub upid: RemoteUpid,
    /// The time at which the task was started (seconds since the UNIX epoch).
    /// Technically this is also contained within the UPID, duplicating it here
    /// allows us to directly access it when sorting in new tasks, without having
    /// to parse the UPID.
    pub starttime: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// The task's status.
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// The task's endtime (seconds since the UNIX epoch).
    pub endtime: Option<i64>,
    /// The destination of an active migration started by PDM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub migration_target: Option<MigrationTarget>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
/// Per remote state.
struct RemoteState {
    /// Per-node state for this remote.
    node_state: HashMap<String, NodeState>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
struct NodeState {
    /// Cutoff timestamp for this node when fetching archived tasks.
    cutoff: i64,
}

/// State needed for task polling.
#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub struct State {
    /// Map of remote -> most recent task starttime (UNIX epoch) in the archive.
    /// This can be used as a cut-off when requesting new task data.
    #[serde(default)]
    remote_state: HashMap<String, RemoteState>,
    /// Tracked tasks which are polled in short intervals.
    #[serde(default)]
    tracked_tasks: HashSet<RemoteUpid>,
}

impl State {
    /// Get tracked tasks.
    pub fn tracked_tasks(&self) -> impl Iterator<Item = &RemoteUpid> {
        self.tracked_tasks.iter()
    }

    /// Get the cutoff timestamp for a node of a remote.
    pub fn cutoff_timestamp(&self, remote_id: &str, node: &str) -> Option<i64> {
        self.remote_state
            .get(remote_id)
            .and_then(|remote_state| remote_state.node_state.get(node))
            .map(|state| state.cutoff)
    }

    /// Add a new tracked task.
    fn add_tracked_task(&mut self, upid: RemoteUpid) {
        self.tracked_tasks.insert(upid);
    }

    /// Remove a tracked task.
    fn remove_tracked_task(&mut self, upid: &RemoteUpid) {
        self.tracked_tasks.remove(upid);
    }

    /// Update the per-node cutoff timestamp with a provided update function.
    fn update_cutoff_timestamp<F: Fn(Option<i64>) -> i64>(
        &mut self,
        remote_id: &str,
        node: &str,
        update_fn: F,
    ) {
        match self.remote_state.get_mut(remote_id) {
            Some(remote_state) => match remote_state.node_state.get_mut(node) {
                Some(node_state) => {
                    node_state.cutoff = update_fn(Some(node_state.cutoff));
                }
                None => {
                    remote_state.node_state.insert(
                        node.to_string(),
                        NodeState {
                            cutoff: update_fn(None),
                        },
                    );
                }
            },
            None => {
                let node_state = HashMap::from_iter([(
                    node.to_string(),
                    NodeState {
                        cutoff: update_fn(None),
                    },
                )]);

                self.remote_state
                    .insert(remote_id.to_string(), RemoteState { node_state });
            }
        }
    }
}

/// Cache for remote tasks.
pub struct TaskCache {
    /// Path where the cache's files should be placed.
    base_path: PathBuf,

    /// Path to the journal (WAL).
    journal_path: PathBuf,

    /// Path to the state file.
    state_path: PathBuf,

    /// Path to the lock file.
    lock_path: PathBuf,

    /// Path to the file containing active tasks.
    active_path: PathBuf,

    /// File permissions for the cache's files.
    create_options: CreateOptions,

    /// Maximum size of the journal. If it grows larger than size after
    /// tasks have been added, it will be applied immediately.
    journal_max_size: u64,

    /// Number of uncompressed archive files to keep. These will be the most recent ones.
    uncompressed_files: u32,

    /// Rotate archive file if it is older than this number of seconds.
    rotate_after: u64,
}

/// A [`TaskCache`] locked for writing.
pub struct WritableTaskCache<'a> {
    cache: &'a TaskCache,
    lock: TaskCacheLock,
}

/// A [`TaskCache`] locked for reading.
pub struct ReadableTaskCache<'a> {
    cache: &'a TaskCache,
    lock: TaskCacheLock,
    /// Archive files found to be corrupted while iterating over tasks. Populated
    /// as tasks are read (see [`InnerTaskArchiveIterator`]); query it via
    /// [`Self::take_corrupted_files`] once iteration is done to trigger a repair.
    corrupted: CorruptedArchiveFiles,
}

/// Lock for the cache.
#[allow(dead_code)]
struct TaskCacheLock(File);

/// Which tasks to fetch from the archive.
pub enum GetTasks {
    /// Get all tasks, finished and running.
    All,
    /// Get all tasks, but skip the archive files that only hold tasks that started before the
    /// given time. The tasks of the other files and of the journal are not filtered by their start
    /// time.
    Since(i64),
    /// Only get running (active) tasks.
    Active,
    #[cfg(test)] // Used by tests, might be used by production code in the future
    /// Only get finished (archived) tasks.
    Archived,
}

/// Map that stores whether a remote node's tasks were successfully
/// fetched.
#[derive(Default)]
pub struct NodeFetchSuccessMap(HashMap<(String, String), bool>);

impl NodeFetchSuccessMap {
    /// Mark a node of a given remote as successful.
    pub fn set_node_success(&mut self, remote: String, node: String) {
        self.0.insert((remote, node), true);
    }

    /// Returns whether tasks from a given node of a remote were successfully fetched.
    pub fn node_successful(&self, remote: &str, node: &str) -> bool {
        matches!(self.0.get(&(remote.into(), node.into())), Some(true))
    }

    /// Merge this map with another.
    pub fn merge(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    /// Forget the results of all nodes of a remote.
    pub fn remove_remote(&mut self, remote: &str) {
        self.0.retain(|(name, _), _| name != remote);
    }
}

impl<'a> ReadableTaskCache<'a> {
    /// Iterate over cached tasks.
    ///
    /// Archive file corruption encountered while iterating is recorded and can be
    /// queried via [`Self::take_corrupted_files`] once iteration is done, so the
    /// caller can trigger a repair.
    pub fn get_tasks(&self, mode: GetTasks) -> Result<TaskArchiveIterator<'_>, Error> {
        self.cache
            .get_tasks_impl(mode, &self.lock, self.corrupted.clone())
            .context("failed to create task archive iterator")
    }

    /// Take the list of archive files that were found to be corrupted while
    /// iterating over tasks returned by [`Self::get_tasks`].
    ///
    /// Corruption is detected lazily while iterating, so this only reflects the
    /// files that were actually read; call it after the iterator has been consumed.
    /// Pass the result to [`WritableTaskCache::request_repair`] to reset the
    /// fetch cutoff and repair the archive on the next fetch cycle.
    pub fn take_corrupted_files(&self) -> Vec<CorruptedArchiveFile> {
        self.corrupted.take()
    }
}

impl<'a> WritableTaskCache<'a> {
    /// Create `max_files` initial task archive files that can be backfilled with the recent task
    /// history from a remote.
    ///
    /// This function only has an effect if there are no archive files yet.
    pub fn init(&self, now: i64, max_files: u32) -> Result<(), Error> {
        if self.cache.archive_files(&self.lock)?.is_empty() {
            for i in 0..max_files {
                self.new_file(
                    now - (i as u64 * self.cache.rotate_after) as i64,
                    i >= self.cache.uncompressed_files,
                )?;
            }
        }

        Ok(())
    }

    /// Start a new archive file with a given timestamp.
    /// `now` is supposed to be a UNIX timestamp (seconds).
    fn new_file(&self, now: i64, compress: bool) -> Result<ArchiveFile, Error> {
        let path = self.cache.archive_path(now, compress);

        let file = ArchiveFile {
            path,
            compressed: compress,
            starttime: now,
        };

        let writer = file.writer(self.cache.create_options)?;
        writer.commit()?;

        Ok(file)
    }

    /// Rotate task archive if the newest archive file is older than `rotate_after`.
    ///
    /// The oldest archive files are removed if the total number of archive files exceeds
    /// `max_files`, also without a rotation. With `None`, no files are removed. `now` is supposed
    /// to be a UNIX timestamp (seconds).
    ///
    /// If there are any duplicate archive files (can happen if `compress` is interrupted at the
    /// wrong time), the uncompressed version is deleted.
    pub fn rotate(&self, now: i64, max_files: Option<u32>) -> Result<bool, Error> {
        let mut did_rotate = false;

        let archive_files_with_dupes = self.cache.archive_files_with_dupes(&self.lock)?;

        // NOTE: Given the naming scheme of the archive files, `archive.{starttime}[.zst]`, the
        // only real way to have duplicates is to have two archives with the same starttimes, one
        // compressed (.zst), one uncompressed. This can occur if there is a crash during `rotate`.
        // Thus, to clean up dupes, we just need to check if there are any duplicate timestamps.

        let mut seen_starttimes = HashSet::with_capacity(archive_files_with_dupes.len());
        let mut archive_files: Vec<ArchiveFile> =
            Vec::with_capacity(archive_files_with_dupes.len());

        for file in archive_files_with_dupes {
            if seen_starttimes.insert(file.starttime) {
                archive_files.push(file);
            } else {
                // Found dupe, remove it. Given the ordering establish by
                // `archive_files_with_dupes`, we get the compressed file first and then the
                // uncompressed, which means that we will remove the uncompressed version
                // if there is a duplicate.
                if let Err(err) = std::fs::remove_file(&file.path) {
                    log::error!(
                        "could not clean up duplicate archive file '{path}': {err}",
                        path = file.path.display()
                    )
                }
            }
        }

        let mut start_new_file = |files: &mut Vec<ArchiveFile>| -> Result<(), Error> {
            let new_file = self.new_file(now, self.cache.uncompressed_files == 0)?;
            files.insert(0, new_file);
            self.apply_journal()?;

            did_rotate = true;
            Ok(())
        };

        match archive_files.first() {
            Some(bound) => {
                if now > bound.starttime && now - bound.starttime >= self.cache.rotate_after as i64
                {
                    start_new_file(&mut archive_files)?;
                }
            }
            None => start_new_file(&mut archive_files)?,
        }

        if let Some(max_files) = max_files {
            while archive_files.len() > max_files as usize {
                // Unwrap is safe because of the length check above
                let to_remove = archive_files.pop().unwrap();
                std::fs::remove_file(&to_remove.path)
                    .with_context(|| format!("failed to remove {}", to_remove.path.display()))?;
            }
        }

        let mut corrupted = Vec::new();

        for file in archive_files
            .iter_mut()
            .skip(self.cache.uncompressed_files as usize)
        {
            if !file.compressed
                && self
                    .compress_archive_file(file)
                    .with_context(|| format!("failed to compress {}", file.path.display()))?
                    == ArchiveFileState::Corrupted
            {
                corrupted.push(CorruptedArchiveFile(file.clone()));
            }
        }

        if !corrupted.is_empty() {
            self.request_repair(&corrupted)?;
        }

        Ok(did_rotate)
    }

    /// Iterate over cached tasks.
    ///
    /// Corruption is not tracked here: the writable cache already repairs the
    /// archive via its write paths (`apply_journal`, `rotate`).
    pub fn get_tasks(&self, mode: GetTasks) -> Result<TaskArchiveIterator<'_>, Error> {
        self.cache
            .get_tasks_impl(mode, &self.lock, Default::default())
            .context("failed to create task archive iterator")
    }

    /// Update task cache contents.
    ///
    /// This is mostly used for adding new tasks to tasks to the cache, but
    /// will also handle dropping finished/failed tracked tasks from the
    /// state file and active file. This is done so that we don't have to update
    /// these files multiple times.
    ///
    /// Running tasks (tasks without an endtime) are placed into the 'active' file in the
    /// task cache base directory. Finished tasks are sorted into `archive.<startime>` archive
    /// files, where `<starttimes>` denotes the lowest permitted start time timestamp for a given
    /// archive file. If a task which was added as running previously is added again, this time in
    /// a finished state, it will be removed from the `active` file and also sorted into
    /// one of the archive files.
    /// Same goes for the list of tracked tasks; the entry in the state file will be removed.
    ///
    /// Crash consistency:
    ///
    /// The state file, which contains the cut-off timestamps for future task fetching, is updated at the
    /// end after all tasks have been added into the archive. Adding tasks is an idempotent
    /// operation; adding the *same* task multiple times does not lead to duplicated entries in the
    /// task archive. Individual archive files are updated atomically, but since
    /// adding tasks can involve updating multiple archive files, the archive could end up
    /// in a partially-updated, inconsistent state in case of a crash.
    /// However, since the state file with the cut-off timestamps is updated last,
    /// the consistency of the archive should be restored at the next update cycle of the archive.
    pub fn update(
        &self,
        new_tasks: Vec<TaskCacheItem>,
        update_state_for_remote: &NodeFetchSuccessMap,
        drop_tracked: HashSet<RemoteUpid>,
    ) -> Result<(), Error> {
        let task_iter = self
            .get_tasks(GetTasks::Active)
            .context("failed to create archive iterator for active tasks")?;

        let mut active_tasks = HashMap::from_iter(task_iter.filter_map(|task| {
            if !drop_tracked.contains(&task.upid) {
                Some((task.upid.clone(), task))
            } else {
                None
            }
        }));

        let mut new_finished_tasks = Vec::new();

        for mut task in new_tasks {
            if task.endtime.is_none() {
                if let Some(previous) = active_tasks.remove(&task.upid) {
                    task.migration_target = task.migration_target.or(previous.migration_target);
                }
                active_tasks.insert(task.upid.clone(), task);
            } else {
                task.migration_target = None;
                new_finished_tasks.push(task);
            }
        }

        let mut state = self.read_state();

        for upid in drop_tracked {
            state.remove_tracked_task(&upid);
        }

        self.write_tasks_to_journal(
            new_finished_tasks,
            &mut active_tasks,
            update_state_for_remote,
            &mut state,
        )?;

        let mut active: Vec<TaskCacheItem> = active_tasks.into_values().collect();

        active.sort_by(compare_tasks_reverse);
        self.write_active_tasks(active.into_iter())
            .context("failed to write active task file when adding tasks")?;
        self.write_state(state)
            .context("failed to update task archive state file when adding tasks")?;

        self.apply_journal_if_too_large()
            .context("could not apply journal early")?;

        Ok(())
    }

    fn write_tasks_to_journal(
        &self,
        finished_tasks: Vec<TaskCacheItem>,
        active_tasks: &mut HashMap<RemoteUpid, TaskCacheItem>,
        node_success_map: &NodeFetchSuccessMap,
        state: &mut State,
    ) -> Result<(), Error> {
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.cache.journal_path())?;

        for task in finished_tasks {
            // Remove this finished task from our set of active tasks.
            active_tasks.remove(&task.upid);

            let native_upid = match task.upid.native_upid() {
                Ok(native_upid) => native_upid,
                Err(err) => {
                    log::error!("could not parse UPID - not saving to task cache: {err:#}");
                    continue;
                }
            };

            let node = super::inventory_node(&native_upid);
            let remote = task.upid.remote();

            if node_success_map.node_successful(remote, node) {
                state.update_cutoff_timestamp(remote, node, |existing| {
                    existing.unwrap_or(0).max(task.starttime)
                });
            }

            serde_json::to_writer(&mut file, &task)?;
            writeln!(&file)?;
        }

        // For all remaining active tasks, set the cutoff timestamp to the
        // start time of the *oldest* running task. This is to avoid
        // gaps in the task archive if tasks run overlappingly
        for task in active_tasks.values() {
            let native_upid = match task.upid.native_upid() {
                Ok(native_upid) => native_upid,
                Err(err) => {
                    log::error!("could not parse UPID: {err:#}");
                    continue;
                }
            };

            let node = super::inventory_node(&native_upid);
            let remote = task.upid.remote();

            if node_success_map.node_successful(remote, node) {
                state.update_cutoff_timestamp(remote, node, |existing| {
                    existing.unwrap_or(i64::MAX).min(task.starttime)
                });
            }
        }

        file.sync_all()?;

        Ok(())
    }

    /// Returns the current size of the journal file.
    fn journal_size(&self) -> Result<u64, Error> {
        let metadata = self
            .cache
            .journal_path()
            .metadata()
            .context("failed to read metadata of journal file")?;

        Ok(metadata.size())
    }

    /// Apply the journal early if it has grown larger than the maximum allowed size.
    fn apply_journal_if_too_large(&self) -> Result<(), Error> {
        let size = self.journal_size()?;

        if size > self.cache.journal_max_size {
            log::info!("task cache journal size {size} bytes, applying early");
            self.apply_journal()?;
        }

        Ok(())
    }

    /// Apply the task journal.
    ///
    /// This will merge all tasks in the journal file into the task archive.
    pub fn apply_journal(&self) -> Result<(), Error> {
        let start = Instant::now();
        let journal_path = self.cache.journal_path();

        let file = match File::open(journal_path) {
            Ok(file) => Box::new(BufReader::new(file)),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };

        log::info!("applying task cache journal");
        let iterator = ArchiveIterator::new(file);

        let mut tasks: Vec<TaskCacheItem> = iterator
            .filter_map(|task| match task {
                Ok(task) => Some(task),
                Err(err) => {
                    log::error!("could not read task from journal file: {err:#}");
                    None
                }
            })
            .collect();

        // The WAL contains tasks in arbitrary order since we always append.
        tasks.sort_by(compare_tasks_reverse);
        tasks.dedup();

        let count = tasks.len();

        let corrupted_archive_files = self.merge_tasks_into_archive(tasks)?;

        // truncate the journal file
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(journal_path)
            .context("failed to truncate journal file")?;

        if !corrupted_archive_files.is_empty() {
            self.request_repair(&corrupted_archive_files)?;
        }

        log::info!(
            "committed {count} tasks in {:.3}.s to task cache archive",
            start.elapsed().as_secs_f32()
        );

        Ok(())
    }

    /// Merge a list of *finished* tasks into the remote task archive files.
    /// The list of task in `tasks` *must* be sorted by their timestamp and UPID (descending by
    /// timestamp, ascending by UPID).
    fn merge_tasks_into_archive(
        &self,
        tasks: Vec<TaskCacheItem>,
    ) -> Result<Vec<CorruptedArchiveFile>, Error> {
        debug_assert!(
            tasks
                .iter()
                .is_sorted_by(|a, b| compare_tasks(a, b).is_ge())
        );

        let files = self
            .cache
            .archive_files(&self.lock)
            .context("failed to read archive files")?;

        let mut files = files.iter().peekable();

        let mut current = files.next();
        let mut next = files.peek();

        let mut corrupted = Vec::new();

        let mut tasks_for_current_file = Vec::new();

        // Tasks are sorted youngest to oldest (biggest start time first)
        for task in tasks {
            // Skip ahead until we have found the correct file.
            while next.is_some() {
                if let Some(current) = current {
                    if task.starttime >= current.starttime {
                        break;
                    }
                    // The next entry's cut-off is larger then the task's start time, that means
                    // we want to finalized the current file by merging all tasks that
                    // should be stored in it...
                    if self
                        .merge_single_archive_file(
                            std::mem::take(&mut tasks_for_current_file),
                            current,
                        )
                        .with_context(|| {
                            format!("failed to merge archive file {}", current.path.display())
                        })?
                        == ArchiveFileState::Corrupted
                    {
                        corrupted.push(CorruptedArchiveFile(current.clone()))
                    };
                }

                // ... and the `current` file to the next entry.
                current = files.next();
                next = files.peek();
            }

            if let Some(current) = current {
                if task.starttime < current.starttime {
                    continue;
                }
            }
            tasks_for_current_file.push(task);
        }

        // Merge tasks for the last file.
        if let Some(current) = current {
            if self
                .merge_single_archive_file(tasks_for_current_file, current)
                .with_context(|| {
                    format!("failed to merge archive file {}", current.path.display())
                })?
                == ArchiveFileState::Corrupted
            {
                corrupted.push(CorruptedArchiveFile(current.clone()));
            }
        }

        Ok(corrupted)
    }

    /// Repair archive files that were detected as corrupted when accessed.
    ///
    /// This resets the task fetching cutoff timestamps to the lower bound of the
    /// oldest corrupted file, so its contents are re-fetched from the remotes on
    /// the next fetch cycle.
    pub fn request_repair(
        &self,
        corrupted_archive_files: &[CorruptedArchiveFile],
    ) -> Result<(), Error> {
        let reset_cutoff = corrupted_archive_files.iter().map(|c| {
            log::warn!(
                "{} seems to be corrupted, attempting recovery by resetting task cutoff timestamps",
                c.0.path.display()
            );
            c.0.starttime
        }).min();

        if let Some(reset_cutoff) = reset_cutoff {
            log::warn!(
                "resetting task cutoff timestamp in state file to {reset_cutoff} to recover task archive"
            );
            let mut state = self.read_state();

            for remote in state.remote_state.values_mut() {
                for node in remote.node_state.values_mut() {
                    node.cutoff = node.cutoff.min(reset_cutoff);
                }
            }

            self.write_state(state).context(
                "failed to write state when resetting cutoff after archive file corruption event",
            )?;
        }

        Ok(())
    }

    /// Add a new tracked task.
    ///
    /// This will insert the task in the list of tracked tasks in the state file,
    /// as well as create an entry in the `active` file.
    pub fn add_tracked_task(&self, task: TaskCacheItem) -> Result<(), Error> {
        let mut state = self.read_state();

        let mut tasks: Vec<TaskCacheItem> = self
            .get_tasks(GetTasks::Active)
            .context("failed to create active task iterator")?
            .collect();

        tasks.retain(|previous| previous.upid != task.upid);
        tasks.push(task.clone());
        tasks.sort_by(compare_tasks_reverse);

        state.add_tracked_task(task.upid);

        self.write_active_tasks(tasks.into_iter())
            .context("failed to write active tasks file when adding tracked task")?;

        self.write_state(state)
            .context("failed to write state when adding tracked task")?;

        Ok(())
    }

    /// Forget the fetch cutoffs and the running tasks of a remote.
    ///
    /// Its finished tasks stay in the archive until they are rotated out.
    pub fn remove_remote(&self, remote: &str) -> Result<(), Error> {
        let mut state = self.read_state();
        state.remote_state.remove(remote);
        state.tracked_tasks.retain(|upid| upid.remote() != remote);

        let tasks: Vec<TaskCacheItem> = self
            .get_tasks(GetTasks::Active)
            .context("failed to create active task iterator")?
            .filter(|task| task.upid.remote() != remote)
            .collect();

        self.write_active_tasks(tasks.into_iter())
            .context("failed to write active tasks file when removing remote")?;

        self.write_state(state)
            .context("failed to write state when removing remote")?;

        Ok(())
    }

    /// Read the state file.
    /// If the state file could not be read or does not exist, the default (empty) state
    /// is returned.
    pub fn read_state(&self) -> State {
        self.cache.read_state()
    }

    /// Write the state file.
    fn write_state(&self, state: State) -> Result<(), Error> {
        let path = self.cache.state_path();

        let data = serde_json::to_vec_pretty(&state)?;

        proxmox_sys::fs::replace_file(path, &data, self.cache.create_options, true)?;

        Ok(())
    }

    /// Write the provided tasks to the 'active' file.
    ///
    /// The tasks are first written to a temporary file, which is then used
    /// to atomically replace the original.
    fn write_active_tasks(&self, tasks: impl Iterator<Item = TaskCacheItem>) -> Result<(), Error> {
        let file = self.cache.active_file();
        let mut writer = file.writer(self.cache.create_options)?;

        writer.write_tasks(tasks)?;
        writer
            .commit()
            .context("could not finalize 'active' file")?;

        Ok(())
    }

    /// Merge `tasks` with an existing archive file.
    /// This function assumes that `tasks` and the pre-existing contents of the archive
    /// file are both sorted descending by starttime (most recent tasks come first).
    /// The task archive must be locked when calling this function.
    fn merge_single_archive_file(
        &self,
        tasks: Vec<TaskCacheItem>,
        file: &ArchiveFile,
    ) -> Result<ArchiveFileState, Error> {
        let mut file_state = ArchiveFileState::Valid;

        if tasks.is_empty() {
            return Ok(file_state);
        }

        let mut writer = file.writer(self.cache.create_options)?;

        let archive_iter = file
            .iter()?
            .with_context(|| {
                format!(
                    "task archive file '{}' disappeared while merging tasks",
                    file.path.display()
                )
            })?
            .flat_map(|item| match item {
                Ok(item) => Some(item),
                Err(err) => {
                    file_state = ArchiveFileState::Corrupted;
                    log::error!("could not read task cache item while merging: {err:#}");
                    None
                }
            })
            .peekable();
        let task_iter = tasks.into_iter().peekable();

        writer.write_tasks(MergeTaskIterator::new(archive_iter, task_iter))?;
        writer.commit()?;

        Ok(file_state)
    }

    /// Compress an existing [`ArchiveFile`].
    ///
    /// This will return `Ok(ArchiveFileState::Corrupted)` if any JSON record could not be
    /// deserialized. This can be used by the caller to handle corruption properly, e.g.
    /// by triggering a rebuild of the affected archive file at the next opportunity.
    fn compress_archive_file(&self, file: &ArchiveFile) -> Result<ArchiveFileState, Error> {
        let mut new_file = file.clone();
        new_file.set_compressed(true);

        let mut file_state = ArchiveFileState::Valid;

        let archive_iter = file
            .iter()?
            .with_context(|| {
                format!(
                    "task archive file '{}' disappeared while merging tasks",
                    file.path.display()
                )
            })?
            .flat_map(|item| match item {
                Ok(item) => Some(item),
                Err(err) => {
                    file_state = ArchiveFileState::Corrupted;
                    log::error!(
                        "could not read task cache item while compressing '{path}': {err:#}",
                        path = file.path.display()
                    );
                    None
                }
            });

        let mut writer = new_file.writer(self.cache.create_options)?;

        writer.write_tasks(archive_iter)?;

        if let Err(err) = writer.commit() {
            log::error!("could not replace {file:?}: {err:#}");

            // don't remove old, uncompressed file if we were not able to put the new file in place
            return Err(err);
        }

        // If we crash here or if `remove_file` fails, we might end up with the original,
        // uncompressed file as well as the new, compressed file. `archive_files` filters
        // duplicates out, so we should never read from the duplicated file. Any left-over
        // duplicates are cleaned during `rotate`.

        std::fs::remove_file(&file.path).context("failed to remove uncompressed archive file")?;

        Ok(file_state)
    }
}

impl TaskCache {
    /// Create a new task cache instance.
    ///
    /// Remember to call `init` or `new_file` on a locked, writable TaskCache
    /// to create the initial archive files.
    pub fn new<P: Into<PathBuf>>(
        path: P,
        create_options: CreateOptions,
        uncompressed: u32,
        rotate_after: u64,
        journal_max_size: u64,
    ) -> Self {
        let base_path = path.into();

        let journal_path = base_path.join(WAL_FILENAME);
        let state_path = base_path.join(STATE_FILENAME);
        let active_path = base_path.join(ACTIVE_FILENAME);
        let lock_path = base_path.join(LOCKFILE_FILENAME);

        Self {
            base_path,
            journal_path,
            state_path,
            active_path,
            lock_path,
            create_options,
            journal_max_size,
            rotate_after,
            uncompressed_files: uncompressed,
        }
    }

    /// Lock the cache for reading.
    pub fn read(&self) -> Result<ReadableTaskCache<'_>, Error> {
        let lock = self.lock_impl(false)?;

        Ok(ReadableTaskCache {
            cache: self,
            lock,
            corrupted: Default::default(),
        })
    }

    /// Lock the cache for writing.
    pub fn write(&self) -> Result<WritableTaskCache<'_>, Error> {
        let lock = self.lock_impl(true)?;

        Ok(WritableTaskCache { cache: self, lock })
    }

    fn lock_impl(&self, exclusive: bool) -> Result<TaskCacheLock, Error> {
        let lockfile = self.lock_path();

        Ok(TaskCacheLock(proxmox_sys::fs::open_file_locked(
            lockfile,
            Duration::from_secs(10),
            exclusive,
            self.create_options,
        )?))
    }

    /// Read the state file.
    /// If the state file could not be read or does not exist, the default (empty) state
    /// is returned.
    pub fn read_state(&self) -> State {
        fn do_read_state(path: &Path) -> Result<State, Error> {
            match std::fs::read(path) {
                Ok(content) => serde_json::from_slice(&content).map_err(|err| err.into()),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(Default::default()),
                Err(err) => Err(err.into()),
            }
        }

        do_read_state(self.state_path()).unwrap_or_else(|err| {
            log::error!("could not read state file: {err:#}");
            Default::default()
        })
    }

    fn get_tasks_impl<'a>(
        &self,
        mode: GetTasks,
        lock: &'a TaskCacheLock,
        corrupted: CorruptedArchiveFiles,
    ) -> Result<TaskArchiveIterator<'a>, Error> {
        let journal_file = self.journal_path();

        match mode {
            GetTasks::All | GetTasks::Since(_) => {
                let since = match mode {
                    GetTasks::Since(since) => Some(since),
                    _ => None,
                };
                let mut archive_files = self.archive_files(lock)?;
                archive_files.reverse();

                // A running task can have started before tasks already in the archive.
                let active = TaskArchiveIterator::new(
                    None,
                    vec![self.active_file()],
                    since,
                    lock,
                    corrupted.clone(),
                )?;
                let finished = TaskArchiveIterator::new(
                    Some(journal_file.into()),
                    archive_files,
                    since,
                    lock,
                    corrupted,
                )?;

                Ok(TaskArchiveIterator {
                    inner: Box::new(MergeTaskIterator::new(
                        finished.inner.peekable(),
                        active.inner.peekable(),
                    )),
                    _lock: lock,
                })
            }
            GetTasks::Active => {
                let archive_files = vec![self.active_file()];

                TaskArchiveIterator::new(None, archive_files, None, lock, corrupted)
            }
            #[cfg(test)]
            GetTasks::Archived => {
                let mut files = self.archive_files(lock)?;
                files.reverse();

                TaskArchiveIterator::new(Some(journal_file.into()), files, None, lock, corrupted)
            }
        }
    }

    /// Returns a list of existing archive files, together with their respective
    /// cut-off timestamp. The result is sorted ascending by cut-off timestamp (most recent one
    /// first).
    /// The task archive should be locked for reading when calling this function.
    fn archive_files_with_dupes(&self, _lock: &TaskCacheLock) -> Result<Vec<ArchiveFile>, Error> {
        let mut names = Vec::new();

        for entry in std::fs::read_dir(&self.base_path)? {
            let entry = entry?;

            let path = entry.path();

            if let Some(file) = Self::parse_archive_filename(&path) {
                names.push(file);
            }
        }

        names.sort_by(|a, b| {
            b.starttime
                .cmp(&a.starttime)
                .then(b.compressed.cmp(&a.compressed))
        });

        Ok(names)
    }

    /// Returns a list of existing archive files, together with their respective
    /// cut-off timestamp. The result is sorted ascending by cut-off timestamp (most recent one
    /// first). Any duplicates (equal starttime but different compression status) are removed.
    ///
    /// The task archive should be locked for reading when calling this function.
    fn archive_files(&self, lock: &TaskCacheLock) -> Result<Vec<ArchiveFile>, Error> {
        let mut names = self.archive_files_with_dupes(lock)?;
        names.dedup_by_key(|e| e.starttime);

        Ok(names)
    }

    fn parse_archive_filename(path: &Path) -> Option<ArchiveFile> {
        let filename = path.file_name()?.to_str()?;
        let filename = filename.strip_prefix(ARCHIVE_FILENAME_PREFIX)?;

        if let Some(starttime) = filename.strip_suffix(ZSTD_EXTENSION_WITH_DOT) {
            let starttime: i64 = starttime.parse().ok()?;

            Some(ArchiveFile {
                path: path.to_path_buf(),
                compressed: true,
                starttime,
            })
        } else {
            let starttime: i64 = filename.parse().ok()?;

            Some(ArchiveFile {
                path: path.to_path_buf(),
                compressed: false,
                starttime,
            })
        }
    }

    /// Return path to the task cache journal (WAL).
    fn journal_path(&self) -> &Path {
        &self.journal_path
    }

    /// Return path to the task cache state file.
    fn state_path(&self) -> &Path {
        &self.state_path
    }

    /// Return path to the file of active tasks.
    fn active_path(&self) -> &Path {
        &self.active_path
    }

    /// Return path to the task cache lock file.
    fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// Construct an archive file path, given it's lower bound timestamp and its compression
    /// status.
    fn archive_path(&self, starttime: i64, compressed: bool) -> PathBuf {
        let suffix = if compressed {
            ZSTD_EXTENSION_WITH_DOT
        } else {
            ""
        };

        self.base_path
            .join(format!("{ARCHIVE_FILENAME_PREFIX}{starttime}{suffix}"))
    }

    /// Return the [`ArchiveFile`] instance for the `active` file.
    fn active_file(&self) -> ArchiveFile {
        ArchiveFile {
            path: self.active_path().into(),
            compressed: false,
            starttime: 0,
        }
    }
}

/// Comparison function for sorting tasks.
/// The tasks are compared based on the task's start time, falling
/// back to the task's UPID as a secondary criterion in case the
/// start times are equal.
fn compare_tasks(a: &TaskCacheItem, b: &TaskCacheItem) -> Ordering {
    a.starttime
        .cmp(&b.starttime)
        .then_with(|| b.upid.to_string().cmp(&a.upid.to_string()))
}

/// Comparison function for sorting tasks, reversed
/// The tasks are compared based on the task's start time, falling
/// back to the task's UPID as a secondary criterion in case the
/// start times are equal.
fn compare_tasks_reverse(a: &TaskCacheItem, b: &TaskCacheItem) -> Ordering {
    compare_tasks(b, a)
}

/// Iterator over the task archive.
pub struct TaskArchiveIterator<'a> {
    inner: Box<dyn Iterator<Item = TaskCacheItem>>,

    /// Lock for this archive. This contains the lock in case we
    /// need to keep the archive locked while iterating over it.
    _lock: &'a TaskCacheLock,
}

impl<'a> TaskArchiveIterator<'a> {
    /// Create a new task archive iterator.
    ///
    /// `files` should be sorted with the most recent archive file *last*. If `since` is set, files
    /// that only hold tasks that started before it are skipped.
    fn new(
        journal: Option<PathBuf>,
        files: Vec<ArchiveFile>,
        since: Option<i64>,
        lock: &'a TaskCacheLock,
        corrupted: CorruptedArchiveFiles,
    ) -> Result<Self, Error> {
        let inner = InnerTaskArchiveIterator::new(files, since, corrupted)
            .filter_map(|res| match res {
                Ok(task) => Some(task),
                Err(err) => {
                    log::error!("could not read task from archive file: {err:#}");
                    None
                }
            })
            .peekable();

        if let Some(journal) = journal {
            let file = File::open(journal);

            match file {
                Ok(file) => {
                    let journal_reader = Box::new(BufReader::new(file));
                    let journal_task_iterator = JournalIterator::new(journal_reader).peekable();
                    let merge_task_iter = MergeTaskIterator::new(journal_task_iterator, inner);

                    Ok(Self {
                        inner: Box::new(merge_task_iter),
                        _lock: lock,
                    })
                }
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self {
                    inner: Box::new(inner),
                    _lock: lock,
                }),
                Err(err) => Err(err.into()),
            }
        } else {
            Ok(Self {
                inner: Box::new(inner),
                _lock: lock,
            })
        }
    }
}

impl Iterator for TaskArchiveIterator<'_> {
    type Item = TaskCacheItem;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

struct InnerTaskArchiveIterator {
    /// Archive files to read.
    files: Vec<ArchiveFile>,
    /// Skip files that only hold tasks that started before this time.
    since: Option<i64>,
    /// Archive iterator we are currently using, and the corresponding archive file, if any.
    current: Option<(Peekable<ArchiveIterator>, ArchiveFile)>,
    /// Archive files found to be corrupted while iterating.
    corrupted: CorruptedArchiveFiles,
}

impl InnerTaskArchiveIterator {
    /// Create a new task archive iterator.
    pub fn new(
        files: Vec<ArchiveFile>,
        since: Option<i64>,
        corrupted: CorruptedArchiveFiles,
    ) -> Self {
        Self {
            files,
            since,
            current: None,
            corrupted,
        }
    }
}

impl Iterator for InnerTaskArchiveIterator {
    type Item = Result<TaskCacheItem, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match &mut self.current {
                Some((current, file)) => match current.next() {
                    Some(res) => {
                        if res.is_err() {
                            // The archive file is corrupted. Record it so a repair can be
                            // triggered by resetting the fetch cutoff to the file's lower
                            // bound. The active file (starttime 0) is rewritten on every
                            // update and needs no cutoff-based repair, so skip it.
                            if file.starttime != 0 {
                                self.corrupted
                                    .borrow_mut()
                                    .push(CorruptedArchiveFile(file.clone()));
                            }
                        }

                        return Some(res.with_context(|| {
                            format!("failed to read from {file}", file = file.path.display())
                        }));
                    }
                    None => {
                        self.current = None;
                    }
                },
                None => 'inner: loop {
                    // Returns `None` if no more files are available, stopping iteration.
                    let next_file = self.files.pop()?;

                    match next_file.iter() {
                        Ok(Some(iter)) => {
                            let mut iter = iter.peekable();
                            // The tasks of a file are sorted with the newest first. The file name
                            // is no bound, as a task can be merged into the previous file before
                            // the rotation starts the file it belongs to.
                            if let (Some(since), Some(Ok(newest))) = (self.since, iter.peek()) {
                                if newest.starttime < since {
                                    continue 'inner;
                                }
                            }
                            self.current = Some((iter, next_file));
                            break 'inner;
                        }
                        Ok(None) => {
                            // File does not exist, nothing to log in this case.
                        }
                        Err(err) => {
                            log::error!(
                                "could not create task archive iterator for {file}, skipping: {err:#}",
                                file = next_file.path.display()
                            )
                        }
                    }
                },
            }
        }
    }
}

/// Archive file.
#[derive(Clone, Debug)]
struct ArchiveFile {
    /// The path to the archive file.
    path: PathBuf,
    /// This archive file is compressed using zstd.
    compressed: bool,
    /// The archive's lowest permitted starttime (seconds since UNIX epoch).
    starttime: i64,
}

impl ArchiveFile {
    /// Create an [`ArchiveIterator`] for this file.
    fn iter(&self) -> Result<Option<ArchiveIterator>, Error> {
        let fd = match File::open(&self.path) {
            Ok(fd) => fd,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(err) => {
                return Err(err.into());
            }
        };

        let iter = if self.compressed {
            let reader = zstd::stream::read::Decoder::new(fd).with_context(|| {
                format!(
                    "failed to create zstd decoder for archive file {}",
                    self.path.display()
                )
            })?;
            ArchiveIterator::new(Box::new(BufReader::new(reader)))
        } else {
            ArchiveIterator::new(Box::new(BufReader::new(fd)))
        };

        Ok(Some(iter))
    }

    /// Create an [`ArchiveFileWriter`] for this archive file.
    fn writer(&self, create_options: CreateOptions) -> Result<ArchiveFileWriter<'_>, Error> {
        let (temp_file, temp_file_path) =
            proxmox_sys::fs::make_tmp_file(&self.path, create_options)?;

        if self.compressed {
            let encoder =
                zstd::stream::write::Encoder::new(temp_file, zstd::DEFAULT_COMPRESSION_LEVEL)?;
            Ok(ArchiveFileWriter {
                archive_file: self,
                writer: Some((ArchiveFileWriterInner::ZstdEncoder(encoder), temp_file_path)),
            })
        } else {
            Ok(ArchiveFileWriter {
                archive_file: self,
                writer: Some((
                    ArchiveFileWriterInner::Plain(BufWriter::new(temp_file)),
                    temp_file_path,
                )),
            })
        }
    }

    /// Set the `compressed` flag and update the path.
    ///
    /// This will *not* compress the existing file contents.
    fn set_compressed(&mut self, compressed: bool) {
        let suffix = if compressed {
            ZSTD_EXTENSION_WITH_DOT
        } else {
            ""
        };

        self.compressed = compressed;

        let starttime = self.starttime;
        self.path
            .set_file_name(format!("{ARCHIVE_FILENAME_PREFIX}{starttime}{suffix}"));
    }
}

/// Writer for an [`ArchiveFile`].
///
/// Instantiate this via [`ArchiveFile::writer`]. When calling [`Self::commit`], the
/// original archive file is replaced with the contents that were written to the writer.
///
/// `[Drop::drop]` will remove the temporary file and effectively discards any pending changes.
struct ArchiveFileWriter<'a> {
    /// The [`ArchiveFile`] instance for the archive file we want to write to.
    archive_file: &'a ArchiveFile,
    /// Writer for the *temporary* intermediate file.
    /// Path to the temporary file that later replaces the original.
    writer: Option<(ArchiveFileWriterInner<'a>, PathBuf)>,
}

enum ArchiveFileWriterInner<'a> {
    ZstdEncoder(Encoder<'a, File>),
    Plain(BufWriter<File>),
}

impl<'a> ArchiveFileWriter<'a> {
    /// Write the contents of an iterator of [`TaskCacheItem`] to this archive file.
    /// The individual items are encoded as JSON followed by a newline.
    pub(crate) fn write_tasks(
        &mut self,
        tasks: impl Iterator<Item = TaskCacheItem>,
    ) -> Result<(), Error> {
        if let Some((writer, _)) = self.writer.as_mut() {
            let writer = match writer {
                ArchiveFileWriterInner::ZstdEncoder(encoder) => encoder as &mut dyn Write,
                ArchiveFileWriterInner::Plain(buf_writer) => buf_writer as &mut dyn Write,
            };

            for task in tasks {
                serde_json::to_writer(&mut *writer, &task)?;
                writeln!(writer)?;
            }
        }

        Ok(())
    }

    /// Finalize and drop the internal writer and replace the original
    /// archive file with the new contents. This method consumes `self`.
    pub(crate) fn commit(mut self) -> Result<(), Error> {
        if let Some((writer, tmp_path)) = self.writer.take() {
            let file = match writer {
                ArchiveFileWriterInner::ZstdEncoder(mut encoder) => {
                    encoder.flush()?;
                    encoder.finish()?
                }
                ArchiveFileWriterInner::Plain(mut buf_writer) => {
                    buf_writer.flush()?;
                    buf_writer.into_inner()?
                }
            };

            file.sync_all()
                .with_context(|| format!("could not fsync {}", tmp_path.display()))?;

            if let Err(err) =
                std::fs::rename(&tmp_path, &self.archive_file.path).with_context(|| {
                    format!(
                        "failed to replace {} with {}",
                        tmp_path.display(),
                        self.archive_file.path.display()
                    )
                })
            {
                if let Err(err) = std::fs::remove_file(&tmp_path) {
                    log::error!(
                        "failed to clean up temporary file {path}: {err:#}",
                        path = tmp_path.display()
                    );
                }

                return Err(err);
            }
        }

        Ok(())
    }
}

impl<'a> Drop for ArchiveFileWriter<'a> {
    fn drop(&mut self) {
        if let Some((_, tmp_path)) = self.writer.take() {
            if let Err(err) = std::fs::remove_file(&tmp_path) {
                log::error!(
                    "failed to clean up temporary file {path}: {err:#}",
                    path = tmp_path.display()
                );
            }
        }
    }
}

/// Marker to signal the state of an [`ArchiveFile`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum ArchiveFileState {
    /// The archive file is valid and contains no errors.
    Valid,
    /// The archive file is corrupted.
    Corrupted,
}

/// Newtype wrapper to make the return type of [`WritableTaskCache::merge_tasks_into_archive`]
/// more expressive.
pub struct CorruptedArchiveFile(ArchiveFile);

/// Shared collection of archive files found to be corrupted while iterating.
///
/// This is populated during read access (see [`InnerTaskArchiveIterator`]) and shared with the
/// [`ReadableTaskCache`]. To request the array of corrupted files after iteration,
/// [`ReadableTaskCache::take_corrupted_files`] can be used.
type CorruptedArchiveFiles = Rc<RefCell<Vec<CorruptedArchiveFile>>>;

/// Iterator that merges two _sorted_ `Iterator<Item = TaskCacheItem>`, returning the items
/// from both iterators sorted.
/// The two iterators are expected to be sorted descendingly based on the task's starttime and
/// ascendingly based on the task's UPID's string representation. This can be
/// achieved by using the [`compare_tasks_reverse`] function when sorting an array of tasks.
struct MergeTaskIterator<T: Iterator<Item = TaskCacheItem>, U: Iterator<Item = TaskCacheItem>> {
    left: Peekable<T>,
    right: Peekable<U>,
}

impl<T, U> MergeTaskIterator<T, U>
where
    T: Iterator<Item = TaskCacheItem>,
    U: Iterator<Item = TaskCacheItem>,
{
    /// Create a new merging iterator.
    fn new(left: Peekable<T>, right: Peekable<U>) -> Self {
        Self { left, right }
    }
}

impl<T, U> Iterator for MergeTaskIterator<T, U>
where
    T: Iterator<Item = TaskCacheItem>,
    U: Iterator<Item = TaskCacheItem>,
{
    type Item = T::Item;

    fn next(&mut self) -> Option<T::Item> {
        let order = match (self.left.peek(), self.right.peek()) {
            (Some(l), Some(r)) => Some(compare_tasks(l, r)),
            (Some(_), None) => Some(Ordering::Greater),
            (None, Some(_)) => Some(Ordering::Less),
            (None, None) => None,
        };

        match order {
            Some(Ordering::Greater) => self.left.next(),
            Some(Ordering::Less) => self.right.next(),
            Some(Ordering::Equal) => {
                // Dedup by consuming the other iterator as well
                let _ = self.right.next();
                self.left.next()
            }
            None => None,
        }
    }
}

/// Iterator for a single task archive file.
///
/// This iterator implements `Iterator<Item = Result<TaskCacheItem, Error>`. When iterating,
/// tasks are read line by line, without leading the entire archive file into memory.
struct ArchiveIterator {
    iter: Lines<Box<dyn BufRead>>,
    failed: bool,
}

impl ArchiveIterator {
    /// Create a new iterator.
    pub fn new(reader: Box<dyn BufRead>) -> Self {
        let lines = reader.lines();

        Self {
            iter: lines,
            failed: false,
        }
    }
}

impl Iterator for ArchiveIterator {
    type Item = Result<TaskCacheItem, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            // Don't return any more items if we have failed reading a line once
            return None;
        }

        self.iter.next().map(|line| match line {
            Ok(line) => Some(serde_json::from_str(&line).context("failed to decode JSON")),
            Err(err) => {
                self.failed = true;
                Some(Err(err).context("failed to read line"))
            }
        })?
    }
}

/// Iterator for journal files. This iterator uses [`ArchiveIterator`] internally, but will eagerly
/// load all tasks into memory to sort and deduplicate them.
struct JournalIterator {
    inner: Box<dyn Iterator<Item = TaskCacheItem>>,
}

impl JournalIterator {
    fn new(file: Box<dyn BufRead>) -> Self {
        let iter = ArchiveIterator::new(file);

        let mut tasks: Vec<TaskCacheItem> = iter
            .flat_map(|task| match task {
                Ok(task) => Some(task),
                Err(err) => {
                    log::error!("could not read task while iterating over journal file: {err:#}");
                    None
                }
            })
            .collect();

        tasks.sort_by(compare_tasks_reverse);
        tasks.dedup();

        Self {
            inner: Box::new(tasks.into_iter()),
        }
    }
}

impl Iterator for JournalIterator {
    type Item = TaskCacheItem;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn archive_filename() {
        let a = TaskCache::parse_archive_filename(&PathBuf::from("/tmp/archive.10000")).unwrap();

        assert_eq!(a.path, PathBuf::from("/tmp/archive.10000"));
        assert_eq!(a.starttime, 10000);
        assert!(!a.compressed);

        let a = TaskCache::parse_archive_filename(&PathBuf::from("/tmp/archive.1234.zst")).unwrap();

        assert_eq!(a.path, PathBuf::from("/tmp/archive.1234.zst"));
        assert_eq!(a.starttime, 1234);
        assert!(a.compressed);
    }

    #[test]
    fn set_compressed_updates_path_in_both_directions() {
        let mut a = TaskCache::parse_archive_filename(&PathBuf::from("/tmp/archive.1000")).unwrap();

        a.set_compressed(true);
        assert_eq!(a.path, PathBuf::from("/tmp/archive.1000.zst"));
        assert!(a.compressed);

        a.set_compressed(false);
        assert_eq!(a.path, PathBuf::from("/tmp/archive.1000"));
        assert!(!a.compressed);
    }

    #[test]
    fn archive_iterator() -> Result<(), Error> {
        let file = r#"
            {"upid":"pve-remote!UPID:pve:00039E4D:002638B8:67B4A9D1:stopall::root@pam:","status":"OK","endtime":12345, "starttime": 1234}
            {"upid":"pbs-remote!UPID:pbs:000002B2:00000158:00000000:674D828C:logrotate::root@pam:","status":"OK","endtime":12345, "starttime": 1234}
            invalid"#
            .trim_start();

        let cursor = Box::new(Cursor::new(file.as_bytes()));
        let mut iter = ArchiveIterator::new(cursor);

        assert_eq!(iter.next().unwrap().unwrap().upid.remote(), "pve-remote");
        assert_eq!(iter.next().unwrap().unwrap().upid.remote(), "pbs-remote");
        assert!(iter.next().unwrap().is_err());
        assert!(iter.next().is_none());

        Ok(())
    }

    fn task(starttime: i64, endtime: Option<i64>) -> TaskCacheItem {
        let status = if endtime.is_some() {
            Some("OK".into())
        } else {
            None
        };

        TaskCacheItem {
            upid: format!(
                "pve-remote!UPID:pve:00039E4D:002638B8:{starttime:08X}:stopall::root@pam:"
            )
            .parse()
            .unwrap(),
            starttime,
            status,
            endtime,
            migration_target: None,
        }
    }

    fn assert_starttimes(cache: &WritableTaskCache, starttimes: &[i64]) {
        let tasks: Vec<i64> = cache
            .get_tasks(GetTasks::All)
            .unwrap()
            .map(|task| task.starttime)
            .collect();

        assert_eq!(&tasks, starttimes);
    }

    fn add_tasks(cache: &WritableTaskCache, tasks: Vec<TaskCacheItem>) -> Result<(), Error> {
        let mut node_map = NodeFetchSuccessMap::default();
        node_map.set_node_success("pve-remote".to_string(), "pve".to_string());

        cache.update(tasks, &node_map, HashSet::new())
    }

    fn get_cutoff(cache: &WritableTaskCache) -> i64 {
        cache
            .read_state()
            .cutoff_timestamp("pve-remote", "pve")
            .unwrap_or(0)
    }

    const DEFAULT_MAX_SIZE: u64 = 10000;
    const DEFAULT_MAX_FILES: u32 = 3;

    fn make_cache() -> Result<(tempfile::TempDir, TaskCache), Error> {
        let tmp_dir = tempfile::tempdir()?;
        let cache = TaskCache::new(tmp_dir.path(), CreateOptions::new(), 1, 0, DEFAULT_MAX_SIZE);

        Ok((tmp_dir, cache))
    }

    fn truncate_archive_file(file: &ArchiveFile) {
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&file.path)
            .expect("file truncated");
    }

    #[test]
    fn test_add_tasks() -> Result<(), Error> {
        let (_tmp_dir, cache) = make_cache().unwrap();
        let cache = cache.write().unwrap();

        cache.new_file(1000, false)?;
        assert_eq!(cache.cache.archive_files(&cache.lock)?.len(), 1);

        add_tasks(&cache, vec![task(1000, Some(1010)), task(1001, Some(1011))])?;

        assert_eq!(get_cutoff(&cache), 1001);

        cache.rotate(1500, Some(DEFAULT_MAX_FILES))?;

        assert_eq!(cache.cache.archive_files(&cache.lock)?.len(), 2);

        add_tasks(&cache, vec![task(1500, Some(1510)), task(1501, Some(1511))])?;
        add_tasks(&cache, vec![task(1200, Some(1210)), task(1300, Some(1310))])?;

        assert_eq!(get_cutoff(&cache), 1501);

        cache.rotate(2000, Some(DEFAULT_MAX_FILES))?;
        assert_eq!(cache.cache.archive_files(&cache.lock)?.len(), 3);

        add_tasks(&cache, vec![task(2000, Some(2010))])?;
        add_tasks(&cache, vec![task(1502, Some(1512))])?;
        add_tasks(&cache, vec![task(1002, Some(1012))])?;

        // These are before the cut-off of 1000, so they will be discarded.
        // add_tasks(&cache, vec![task(800, true), task(900, true)])?;

        // This one should be deduped
        add_tasks(&cache, vec![task(1000, Some(1010))])?;

        assert_starttimes(
            &cache,
            &[2000, 1502, 1501, 1500, 1300, 1200, 1002, 1001, 1000],
        );

        cache.rotate(2500, Some(DEFAULT_MAX_FILES))?;

        assert_eq!(cache.cache.archive_files(&cache.lock)?.len(), 3);

        assert_starttimes(&cache, &[2000, 1502, 1501, 1500]);

        cache.rotate(3000, Some(DEFAULT_MAX_FILES))?;
        assert_eq!(cache.cache.archive_files(&cache.lock)?.len(), 3);

        assert_starttimes(&cache, &[2000]);

        Ok(())
    }

    #[test]
    fn older_active_task_does_not_hide_journal_archive_overlap() -> Result<(), Error> {
        let (_tmp_dir, cache) = make_cache()?;
        let cache = cache.write()?;
        cache.new_file(1000, false)?;

        let finished = task(1100, Some(1110));
        add_tasks(&cache, vec![task(1000, None), finished.clone()])?;
        cache.apply_journal()?;
        add_tasks(&cache, vec![finished.clone(), finished])?;

        assert_starttimes(&cache, &[1100, 1000]);
        Ok(())
    }

    #[test]
    fn test_active_tasks_are_migrated_to_archive() -> Result<(), Error> {
        let (_tmp_dir, cache) = make_cache().unwrap();
        let cache = cache.write().unwrap();

        cache.new_file(1000, false)?;
        add_tasks(&cache, vec![task(1000, None), task(1001, None)])?;
        assert_eq!(cache.get_tasks(GetTasks::Active)?.count(), 2);

        add_tasks(&cache, vec![task(1000, Some(1010)), task(1001, Some(1011))])?;

        assert_starttimes(&cache, &[1001, 1000]);

        assert_eq!(cache.get_tasks(GetTasks::Active)?.count(), 0);

        Ok(())
    }

    #[test]
    fn archive_files_before_since_are_skipped() -> Result<(), Error> {
        let (_tmp_dir, cache) = make_cache().unwrap();
        let cache = cache.write().unwrap();

        for starttime in [1000, 2000, 3000] {
            cache.new_file(starttime, false)?;
        }
        add_tasks(
            &cache,
            vec![
                task(1500, Some(1510)),
                task(2500, Some(2510)),
                task(3500, Some(3510)),
            ],
        )?;
        cache.apply_journal()?;
        add_tasks(&cache, vec![task(1600, Some(1610)), task(3600, None)])?;

        let starttimes = |since| {
            cache
                .get_tasks(GetTasks::Since(since))
                .unwrap()
                .map(|task| task.starttime)
                .collect::<Vec<i64>>()
        };

        // The journal is always included.
        assert_eq!(starttimes(2000), [3600, 3500, 2500, 1600]);
        assert_eq!(starttimes(2600), [3600, 3500, 1600]);
        assert_eq!(starttimes(3000), [3600, 3500, 1600]);
        assert_eq!(starttimes(3700), [1600]);
        assert_eq!(starttimes(500), [3600, 3500, 2500, 1600, 1500]);

        Ok(())
    }

    #[test]
    fn task_merged_before_the_rotation_is_not_skipped() -> Result<(), Error> {
        let (_tmp_dir, cache) = make_cache().unwrap();
        let cache = cache.write().unwrap();

        // The task is applied while the file of 1000 is the newest, the rotation then starts the
        // file of 2000 and compresses the older one.
        cache.new_file(1000, false)?;
        add_tasks(&cache, vec![task(2500, Some(2510))])?;
        cache.apply_journal()?;
        cache.rotate(2000, Some(DEFAULT_MAX_FILES))?;

        let since = |mode| {
            cache
                .get_tasks(mode)
                .unwrap()
                .filter(|task| task.starttime >= 2000)
                .map(|task| task.starttime)
                .collect::<Vec<i64>>()
        };
        assert_eq!(since(GetTasks::Since(2000)), [2500]);
        assert_eq!(since(GetTasks::All), [2500]);

        Ok(())
    }

    #[test]
    fn test_init() -> Result<(), Error> {
        let (_tmp_dir, mut cache) = make_cache().unwrap();
        cache.rotate_after = 100;
        let cache = cache.write().unwrap();

        cache.init(1000, DEFAULT_MAX_FILES)?;
        assert_eq!(cache.cache.archive_files(&cache.lock)?.len(), 3);

        add_tasks(
            &cache,
            vec![
                task(1050, Some(1060)),
                task(950, Some(960)),
                task(850, Some(860)),
            ],
        )?;

        assert_eq!(cache.get_tasks(GetTasks::Archived)?.count(), 3);

        Ok(())
    }

    fn add_finished_tracked(cache: &WritableTaskCache, starttime: i64) -> Result<(), Error> {
        let t = task(starttime, Some(starttime + 10));
        let upid = t.upid.clone();

        let mut node_map = NodeFetchSuccessMap::default();
        node_map.set_node_success("pve-remote".to_string(), "pve".to_string());

        cache.update(vec![t], &node_map, HashSet::from_iter([upid]))
    }

    #[test]
    fn test_tracking_tasks() -> Result<(), Error> {
        let (_tmp_dir, mut cache) = make_cache().unwrap();
        cache.rotate_after = 100;
        let cache = cache.write().unwrap();

        cache.init(1000, DEFAULT_MAX_FILES)?;

        cache.add_tracked_task(task(1050, Some(1060)))?;

        assert_eq!(cache.get_tasks(GetTasks::Active)?.count(), 1);
        cache.add_tracked_task(task(1060, Some(1070)))?;
        assert_eq!(cache.get_tasks(GetTasks::Active)?.count(), 2);

        assert_eq!(cache.read_state().tracked_tasks().count(), 2);

        // Mark first task as finished
        add_finished_tracked(&cache, 1050)?;

        assert_eq!(cache.get_tasks(GetTasks::Active)?.count(), 1);
        assert_eq!(cache.get_tasks(GetTasks::Archived)?.count(), 1);
        assert_eq!(cache.read_state().tracked_tasks().count(), 1);

        // Mark second task as finished
        add_finished_tracked(&cache, 1060)?;

        assert_eq!(cache.get_tasks(GetTasks::Active)?.count(), 0);
        assert_eq!(cache.get_tasks(GetTasks::Archived)?.count(), 2);
        assert_eq!(cache.read_state().tracked_tasks().count(), 0);

        Ok(())
    }

    #[test]
    fn migration_target_survives_an_active_update_but_is_not_archived() -> Result<(), Error> {
        let (_tmp_dir, cache) = make_cache()?;
        let mut migration = task(1000, None);
        migration.upid =
            "pve-remote!UPID:pve:00039E4D:002638B8:000003E8:qmigrate:100:root@pam:".parse()?;
        let target = MigrationTarget {
            remote: "target-remote".into(),
            node: Some("pve2".into()),
        };
        cache.write()?.add_tracked_task(TaskCacheItem {
            migration_target: Some(target.clone()),
            ..migration.clone()
        })?;

        let cache = cache.write()?;
        add_tasks(&cache, vec![migration.clone()])?;
        let active: Vec<_> = cache.get_tasks(GetTasks::Active)?.collect();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].migration_target.as_ref(), Some(&target));

        migration.endtime = Some(1010);
        add_tasks(&cache, vec![migration])?;
        assert_eq!(cache.get_tasks(GetTasks::Active)?.count(), 0);
        let archived: Vec<_> = cache.get_tasks(GetTasks::Archived)?.collect();
        assert_eq!(archived.len(), 1);
        assert!(archived[0].migration_target.is_none());
        Ok(())
    }

    #[test]
    fn removing_remote_drops_its_state() -> Result<(), Error> {
        let (_tmp_dir, cache) = make_cache()?;
        let cache = cache.write()?;

        let other = TaskCacheItem {
            upid: "other-remote!UPID:pve:00039E4D:002638B8:000003E8:stopall::root@pam:".parse()?,
            ..task(1000, None)
        };
        let mut node_map = NodeFetchSuccessMap::default();
        node_map.set_node_success("pve-remote".to_string(), "pve".to_string());
        node_map.set_node_success("other-remote".to_string(), "pve".to_string());
        cache.update(
            vec![task(900, Some(910)), task(1000, None), other.clone()],
            &node_map,
            HashSet::new(),
        )?;
        cache.add_tracked_task(task(1100, None))?;

        cache.remove_remote("pve-remote")?;

        let state = cache.read_state();
        assert_eq!(state.cutoff_timestamp("pve-remote", "pve"), None);
        assert_eq!(state.cutoff_timestamp("other-remote", "pve"), Some(1000));
        assert_eq!(state.tracked_tasks().count(), 0);

        let active: Vec<TaskCacheItem> = cache.get_tasks(GetTasks::Active)?.collect();
        assert_eq!(active, [other]);
        assert_eq!(cache.get_tasks(GetTasks::Archived)?.count(), 1);

        Ok(())
    }

    #[test]
    fn journal_is_applied_if_max_size_exceeded() -> Result<(), Error> {
        // Should be *just* enough to fit a single task, which means that we apply the journal
        // after adding a second one.
        const ENOUGH_FOR_SINGLE_TASK: u64 = 200;

        let (_tmp_dir, mut cache) = make_cache().unwrap();
        cache.rotate_after = 100;
        cache.journal_max_size = ENOUGH_FOR_SINGLE_TASK;
        let cache = cache.write().unwrap();

        add_tasks(&cache, vec![task(1000, Some(1010))])?;
        assert!(cache.journal_size()? > 0);

        add_tasks(&cache, vec![task(1000, Some(1010))])?;

        assert_eq!(cache.journal_size()?, 0);

        Ok(())
    }

    #[test]
    fn cutoff_is_oldest_running_task() {
        let (_tmp_dir, cache) = make_cache().unwrap();
        let cache = cache.write().unwrap();

        cache.init(500, DEFAULT_MAX_FILES).unwrap();

        // Establish the baseline cutoff with a single, finished task
        add_tasks(&cache, vec![task(900, Some(910))]).unwrap();
        assert_eq!(get_cutoff(&cache), 900);

        // Add two running tasks
        add_tasks(&cache, vec![task(1000, None), task(1100, None)]).unwrap();
        assert_eq!(cache.get_tasks(GetTasks::Active).unwrap().count(), 2);
        assert_eq!(cache.get_tasks(GetTasks::Archived).unwrap().count(), 1);

        // Two new *running* tasks, cutoff should remain the same
        assert_eq!(get_cutoff(&cache), 900);

        add_tasks(&cache, vec![task(1000, None), task(1100, Some(1150))]).unwrap();
        assert_eq!(cache.get_tasks(GetTasks::Active).unwrap().count(), 1);
        assert_eq!(cache.get_tasks(GetTasks::Archived).unwrap().count(), 2);

        // The cutoff should stick to the *oldest* running task
        assert_eq!(get_cutoff(&cache), 1000);

        add_tasks(&cache, vec![task(1000, Some(1200)), task(1100, Some(1150))]).unwrap();
        // If there is no running task anymore, the youngest finished tasks' starttime determines
        // the cutoff
        assert_eq!(get_cutoff(&cache), 1100);
        assert_eq!(cache.get_tasks(GetTasks::Active).unwrap().count(), 0);
        assert_eq!(cache.get_tasks(GetTasks::Archived).unwrap().count(), 3);
    }

    #[test]
    #[allow(clippy::get_first)]
    fn archive_file_rotation() {
        let (_tmp_dir, mut cache) = make_cache().unwrap();
        cache.rotate_after = 100;
        cache.uncompressed_files = 1;

        let cache = cache.write().unwrap();
        cache.init(1000, 2).unwrap();

        add_tasks(&cache, vec![task(1010, Some(1011)), task(1020, Some(1021))]).unwrap();
        cache.apply_journal().unwrap();

        cache.rotate(1100, Some(2)).unwrap();

        let files = cache.cache.archive_files(&cache.lock).unwrap();
        assert_eq!(files.len(), 2);
        let first = files.get(0).unwrap();
        let second = files.get(1).unwrap();

        assert!(!first.compressed);
        assert_eq!(first.starttime, 1100);
        assert!(second.compressed);
        assert_eq!(second.starttime, 1000);

        assert_eq!(first.iter().unwrap().unwrap().count(), 0);
        assert_eq!(second.iter().unwrap().unwrap().count(), 2);

        add_tasks(&cache, vec![task(1110, Some(1111))]).unwrap();
        cache.apply_journal().unwrap();

        cache.rotate(1200, Some(2)).unwrap();

        add_tasks(&cache, vec![task(1210, Some(1211))]).unwrap();
        cache.apply_journal().unwrap();

        let files = cache.cache.archive_files(&cache.lock).unwrap();
        assert_eq!(files.len(), 2);
        let first = files.get(0).unwrap();
        let second = files.get(1).unwrap();

        assert!(!first.compressed);
        assert_eq!(first.starttime, 1200);
        assert!(second.compressed);
        assert_eq!(second.starttime, 1100);

        assert_eq!(first.iter().unwrap().unwrap().count(), 1);
        assert_eq!(second.iter().unwrap().unwrap().count(), 1);

        cache.rotate(1300, Some(2)).unwrap();

        let files = cache.cache.archive_files(&cache.lock).unwrap();
        assert_eq!(files.len(), 2);
        let first = files.get(0).unwrap();
        let second = files.get(1).unwrap();

        assert!(!first.compressed);
        assert_eq!(first.starttime, 1300);
        assert!(second.compressed);
        assert_eq!(second.starttime, 1200);

        assert_eq!(first.iter().unwrap().unwrap().count(), 0);
        assert_eq!(second.iter().unwrap().unwrap().count(), 1);
    }

    #[test]
    fn lowering_max_files_removes_the_oldest_files() {
        let (_tmp_dir, mut cache) = make_cache().unwrap();
        cache.rotate_after = 100;

        let cache = cache.write().unwrap();
        cache.init(1000, 3).unwrap();

        // Not due for a rotation, but over the new limit.
        assert!(!cache.rotate(1050, Some(2)).unwrap());

        let starttimes: Vec<i64> = cache
            .cache
            .archive_files(&cache.lock)
            .unwrap()
            .iter()
            .map(|file| file.starttime)
            .collect();
        assert_eq!(starttimes, [1000, 900]);
    }

    #[test]
    fn corrupted_archive_file_does_not_lead_to_endless_loop() {
        let (_tmp_dir, cache) = make_cache().unwrap();
        let cache = cache.write().unwrap();

        // Create compressed file
        cache.new_file(1000, true).unwrap();
        add_tasks(&cache, vec![task(1100, Some(1110))]).unwrap();
        cache.apply_journal().unwrap();

        assert_eq!(cache.get_tasks(GetTasks::Archived).unwrap().count(), 1);

        let files = cache.cache.archive_files(&cache.lock).unwrap();
        let file = files.first().expect("there is one archive file");

        // truncate existing compressed file, corrupting the zstd file header
        truncate_archive_file(file);

        assert_eq!(cache.get_tasks(GetTasks::Archived).unwrap().count(), 0);
    }

    #[test]
    fn temporary_file_when_writer_lives_is_not_enumerated() {
        let (_tmp_dir, mut cache) = make_cache().unwrap();
        cache.rotate_after = 100;
        cache.uncompressed_files = 1;

        let cache = cache.write().unwrap();
        cache.init(1000, 2).unwrap();

        let files = cache.cache.archive_files(&cache.lock).unwrap();

        assert_eq!(files.len(), 2);

        let _writer = files
            .first()
            .unwrap()
            .writer(cache.cache.create_options)
            .unwrap();

        let files = cache.cache.archive_files(&cache.lock).unwrap();
        assert_eq!(
            files.len(),
            2,
            "the tmp file created by the writer should not show up in the list of archive files"
        );
    }

    #[test]
    fn reset_cutoff_timestamp_after_corruption() {
        let testcases = [
            (
                "corruption of task file with lower bound of 900 determines the new cutoff",
                vec![
                    task(810, Some(811)),
                    task(910, Some(911)),
                    task(1010, Some(1011)),
                ],
                900,
            ),
            (
                "older active task determines cutoff",
                vec![
                    task(810, None),
                    task(910, Some(920)),
                    task(1010, Some(1011)),
                ],
                810,
            ),
        ];

        for (description, initial_tasks, expected_cutoff) in testcases {
            let (_tmp_dir, mut cache) = make_cache().unwrap();
            cache.rotate_after = 100;
            let cache = cache.write().unwrap();

            cache.init(1000, DEFAULT_MAX_FILES).unwrap();

            add_tasks(&cache, initial_tasks).unwrap();

            cache.apply_journal().unwrap();

            let files = cache.cache.archive_files(&cache.lock).unwrap();
            let file = files.get(1).expect("there is one archive file");

            assert_eq!(file.starttime, 900);
            assert!(
                file.compressed,
                "the file we are about to corrupt should be compressed"
            );

            // truncate existing compressed file, corrupting the zstd file header
            truncate_archive_file(file);

            add_tasks(&cache, vec![task(920, Some(930))]).unwrap();

            // When applying the journal and writing to the corrupted file, the cache
            // should notice that something is broken and reset the cutoff timestamp to the
            // start of the affected archive file, resulting in a repair in the
            // next fetch cycle
            cache.apply_journal().unwrap();
            assert_eq!(get_cutoff(&cache), expected_cutoff, "{}", description);
        }
    }

    #[test]
    fn reset_cutoff_after_corruption_during_read() {
        let (_tmp_dir, mut cache) = make_cache().unwrap();
        cache.rotate_after = 100;

        // Populate the archive and corrupt one of the compressed files. Scope the
        // writable cache so its exclusive lock is released before we read.
        {
            let writable = cache.write().unwrap();
            writable.init(1000, DEFAULT_MAX_FILES).unwrap();

            add_tasks(
                &writable,
                vec![
                    task(810, Some(811)),
                    task(910, Some(911)),
                    task(1010, Some(1011)),
                ],
            )
            .unwrap();
            writable.apply_journal().unwrap();

            assert_eq!(get_cutoff(&writable), 1010);

            let files = writable.cache.archive_files(&writable.lock).unwrap();
            let file = files.get(1).expect("there is a second archive file");
            assert_eq!(file.starttime, 900);

            // truncate existing compressed file, corrupting the zstd file header
            truncate_archive_file(file);
        }

        // A read access should notice the corruption while iterating. The caller can
        // then query the corrupted files and, after releasing the read lock, reset the
        // cutoff timestamp to the lower bound of the corrupted file so the next fetch
        // cycle repairs it.
        let corrupted = {
            let readable = cache.read().unwrap();
            let count = readable.get_tasks(GetTasks::All).unwrap().count();

            // The task in the corrupted file (starttime 910) is skipped.
            assert_eq!(count, 2);

            readable.take_corrupted_files()
        };

        assert_eq!(corrupted.len(), 1);

        {
            let writable = cache.write().unwrap();

            writable.request_repair(&corrupted).unwrap();

            assert_eq!(
                get_cutoff(&writable),
                900,
                "cutoff should be reset to the corrupted file's lower bound after a read"
            );
        }
    }

    #[test]
    fn reset_cutoff_after_compressing_corrupted() {
        let (_tmp_dir, mut cache) = make_cache().unwrap();
        cache.rotate_after = 100;
        cache.uncompressed_files = 1;

        let cache = cache.write().unwrap();
        cache.init(1000, 2).unwrap();

        add_tasks(&cache, vec![task(1010, Some(1011)), task(1020, Some(1021))]).unwrap();
        cache.apply_journal().unwrap();

        assert_eq!(get_cutoff(&cache), 1020);

        let files = cache.cache.archive_files(&cache.lock).unwrap();
        let first = files.first().unwrap();

        std::fs::write(&first.path, "some invalid\nthis is no valid json").unwrap();

        cache.rotate(1100, Some(2)).unwrap();

        assert_eq!(
            get_cutoff(&cache),
            1000,
            "cutoff timestamp should be reset to the lower bound of the corrupted archive file"
        );
    }

    /// Ensure that if for any reason there exist multiple files with the same start time (only
    /// possible if one of them is compressed and the other one uncompressed), we only return one
    /// of them. Also verify that compressed files are preferred.
    #[test]
    #[allow(clippy::get_first)]
    fn dedup_duplicate_archive_files() {
        let (_tmp_dir, mut cache) = make_cache().unwrap();
        cache.rotate_after = 100;
        cache.uncompressed_files = 1;

        let cache = cache.write().unwrap();

        cache.new_file(1000, false).unwrap();
        cache.new_file(1000, true).unwrap();
        cache.new_file(2000, true).unwrap();
        cache.new_file(2000, false).unwrap();

        let files = cache.cache.archive_files(&cache.lock).unwrap();

        assert_eq!(files.len(), 2);
        let first = files.get(0).unwrap();
        let second = files.get(1).unwrap();

        assert!(first.compressed);
        assert_eq!(first.starttime, 2000);

        assert!(second.compressed);
        assert_eq!(second.starttime, 1000);

        let files = cache.cache.archive_files_with_dupes(&cache.lock).unwrap();
        assert_eq!(files.len(), 4);

        cache.rotate(2050, Some(DEFAULT_MAX_FILES)).unwrap();

        let files = cache.cache.archive_files_with_dupes(&cache.lock).unwrap();
        assert_eq!(files.len(), 2);

        let first = files.get(0).unwrap();
        let second = files.get(1).unwrap();

        assert!(first.compressed);
        assert_eq!(first.starttime, 2000);

        assert!(second.compressed);
        assert_eq!(second.starttime, 1000);
    }
}
