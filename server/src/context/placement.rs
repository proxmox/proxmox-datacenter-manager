use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::Error;
use proxmox_product_config::ProductConfig;
use proxmox_router::http_err;
use proxmox_section_config::typed::SectionConfigData;

use pdm_api_types::folders::folder_ancestry;
use pdm_api_types::{ConfigDigest, remotes::Remote};
use pdm_config::folders::{self, FolderTree};
use pdm_config::remotes::RemoteConfig;

#[cfg(test)]
mod tests;

/// Attempts to read both files without either changing in between.
const READ_ATTEMPTS: usize = 3;

/// A read result. The error keeps its cause for the log; callers only see a [`PlacementError`].
type Source<T> = Result<(T, ConfigDigest), Error>;

/// Placement data that cannot be used. API callers receive a 503, the cache logs the cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlacementError {
    Remotes,
    Folders,
    Changing,
}

impl fmt::Display for PlacementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Remotes => "remote configuration unavailable",
            Self::Folders => "folder configuration unavailable",
            Self::Changing => "placement configuration changed while reading",
        })
    }
}

impl From<PlacementError> for Error {
    fn from(err: PlacementError) -> Self {
        http_err!(SERVICE_UNAVAILABLE, "{err}")
    }
}

/// The folders whose grants a remote inherits.
#[derive(Debug, PartialEq, Eq)]
pub enum Home<'a> {
    /// A configured remote outside any folder.
    Unfiled,
    /// Filed in the folder at this path, and so below its parents.
    Filed(&'a str),
    /// Not a configured remote, or filed in a missing folder. Such a remote inherits nothing.
    Unknown,
}

/// The two public configuration files used to resolve folder membership and permissions.
pub struct PlacementIndex {
    remotes: Source<SectionConfigData<Remote>>,
    folders: Source<FolderTree>,
    members: HashMap<String, Arc<HashSet<String>>>,
}

impl PlacementIndex {
    /// Read both files without the cache. Writers save what they read, so they must load under
    /// their lock instead of starting from a cached revision.
    pub(crate) fn load(product: &ProductConfig, source: &dyn RemoteConfig) -> Self {
        Self::new(source.read(), folders::config(product))
    }

    pub(crate) fn new(
        remotes: Source<SectionConfigData<Remote>>,
        folders: Source<FolderTree>,
    ) -> Self {
        let mut members = HashMap::<_, Arc<HashSet<_>>>::new();
        if let Ok((folders, _)) = &folders {
            members.extend(
                folders
                    .entries()
                    .keys()
                    .cloned()
                    .map(|id| (id, Arc::default())),
            );
        }
        if let Ok((remotes, _)) = &remotes {
            for (id, remote) in remotes.iter() {
                if let Some(home) = &remote.folder {
                    if folders.as_ref().is_ok_and(|(tree, _)| tree.contains(home)) {
                        for ancestor in folder_ancestry(home) {
                            Arc::make_mut(members.get_mut(ancestor).unwrap()).insert(id.to_owned());
                        }
                    }
                }
            }
        }
        Self {
            remotes,
            folders,
            members,
        }
    }

    pub fn remotes(&self) -> Result<&(SectionConfigData<Remote>, ConfigDigest), PlacementError> {
        self.remotes.as_ref().map_err(|_| PlacementError::Remotes)
    }

    pub fn folders(&self) -> Result<&(FolderTree, ConfigDigest), PlacementError> {
        self.folders.as_ref().map_err(|_| PlacementError::Folders)
    }

    /// None denotes an unknown folder; a known empty folder has an empty set.
    pub fn members(&self, id: &str) -> Result<Option<Arc<HashSet<String>>>, PlacementError> {
        self.folders()?;
        self.remotes()?;
        Ok(self.members.get(id).cloned())
    }

    /// Only a remote with a home depends on the folder configuration.
    pub fn home(&self, remote: &str) -> Result<Home<'_>, PlacementError> {
        let Some(entry) = self.remotes()?.0.get(remote) else {
            return Ok(Home::Unknown);
        };
        let Some(home) = &entry.folder else {
            return Ok(Home::Unfiled);
        };
        Ok(if self.folders()?.0.contains(home) {
            Home::Filed(home)
        } else {
            Home::Unknown
        })
    }

    fn diagnostics(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if let Err(err) = &self.remotes {
            errors.push(format!("remotes.cfg: {err:#}"));
        }
        match &self.folders {
            Err(err) => errors.push(format!("folders.cfg: {err:#}")),
            Ok((tree, _)) => {
                for (id, remote) in self.remotes.iter().flat_map(|(remotes, _)| remotes.iter()) {
                    match &remote.folder {
                        Some(home) if !tree.contains(home) => errors.push(format!(
                            "remotes.cfg: remote '{id}' refers to missing folder '{home}'"
                        )),
                        _ => (),
                    }
                }
            }
        }
        errors.sort_unstable();
        errors
    }
}

/// The revision of a configuration file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stamp {
    Untracked,
    Missing,
    /// Writers replace the file, so a new revision has a new inode even within one timestamp tick.
    File {
        dev: u64,
        ino: u64,
        len: u64,
        modified: SystemTime,
    },
    Unavailable,
}

impl Stamp {
    pub(crate) fn read(path: &Path) -> Self {
        let file = fs::metadata(path).and_then(|meta| {
            Ok(Self::File {
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
                modified: meta.modified()?,
            })
        });
        match file {
            Ok(stamp) => stamp,
            Err(err) if err.kind() == ErrorKind::NotFound => Self::Missing,
            Err(_) => Self::Unavailable,
        }
    }

    fn cacheable(&self) -> bool {
        matches!(self, Self::Missing | Self::File { .. })
    }
}

#[derive(Default)]
struct CacheState {
    entry: Option<((Stamp, Stamp), Arc<PlacementIndex>)>,
    diagnostics: Vec<String>,
}

/// Serves lock-free readers. Writers load under their lock with [`PlacementIndex::load`].
#[derive(Default)]
pub(super) struct PlacementCache {
    state: Mutex<CacheState>,
}

impl PlacementCache {
    pub(super) fn get(
        &self,
        product: &ProductConfig,
        source: &dyn RemoteConfig,
    ) -> Result<Arc<PlacementIndex>, PlacementError> {
        let path = product.config_dir().join(folders::FILENAME);
        let stamps = || {
            (
                source.config_path().map_or(Stamp::Untracked, Stamp::read),
                Stamp::read(&path),
            )
        };
        let mut cache = self.state.lock().unwrap();
        for _ in 0..READ_ATTEMPTS {
            let before = stamps();
            if let Some((_, index)) = cache
                .entry
                .as_ref()
                .filter(|(revision, _)| revision == &before)
            {
                return Ok(Arc::clone(index));
            }
            cache.entry = None;
            let index = Arc::new(PlacementIndex::load(product, source));
            if before != stamps() {
                continue;
            }
            let diagnostics = index.diagnostics();
            for error in &diagnostics {
                if !cache.diagnostics.contains(error) {
                    log::error!("placement at {before:?}: {error}");
                }
            }
            cache.diagnostics = diagnostics;
            // Keep secrets of legacy remotes.cfg entries out of the long-lived cache. Until a
            // remote write moves them to the shadow file, every lookup parses both files again.
            let can_retain = index.remotes.as_ref().is_ok_and(|(remotes, _)| {
                remotes
                    .values()
                    .all(|remote| remote.token == "-" || remote.token.is_empty())
            });
            if before.0.cacheable() && before.1.cacheable() && can_retain && index.folders.is_ok() {
                cache.entry = Some((before, Arc::clone(&index)));
            }
            return Ok(index);
        }
        Err(PlacementError::Changing)
    }
}
