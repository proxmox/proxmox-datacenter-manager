use std::collections::BTreeSet;
use std::ops::Deref;
use std::sync::{Arc, RwLock};

use anyhow::{Error, format_err};
use proxmox_access_control::acl::{self, AclTree};
use proxmox_access_control::init::AccessControlConfig as _;
use proxmox_product_config::ApiLockGuard;
use proxmox_router::{UserInformation, http_bail, http_err};

use pdm_api_types::folders::folder_is_below;
use pdm_api_types::remotes::Remote;
use pdm_api_types::{
    AccessControlConfig, Authid, ConfigDigest, PRIV_RESOURCE_MODIFY, acl_path_components,
};
use pdm_config::read_stamped;
use proxmox_section_config::typed::SectionConfigData;

use super::Access;
use crate::context::{Home, PdmApplication, PlacementError, PlacementIndex, Stamp};

mod projection;
#[cfg(test)]
mod tests;

/// Privileges below a path, and the placement source that left part of the subtree out.
type Below = (u64, Option<PlacementError>);

/// The revision of the ACL file. A placement read while it stays the same belongs to the ACL loaded
/// with it, so that a grant and a placement that never existed together cannot combine.
fn acl_revision() -> Stamp {
    super::ACL_FILE
        .get()
        .map_or(Stamp::Untracked, |path| Stamp::read(path))
}

/// Read `acl.cfg` directly from disk, binding its [`Stamp`] to the opened file descriptor (or
/// [`Stamp::Missing`] on `ENOENT`). Retries if an in-place modification is detected while reading.
fn read_uncached_acl() -> Result<(Stamp, Arc<AclTree>), Error> {
    let Some(path) = super::ACL_FILE.get() else {
        return Ok((Stamp::Untracked, Arc::new(acl::config()?.0)));
    };

    for _ in 0..3 {
        let file = read_stamped(path)
            .map_err(|err| format_err!("unable to read '{}' - {err}", path.display()))?;
        if !file.stable {
            continue;
        }
        let acl = Arc::new(AclTree::from_raw(&file.content)?);
        return Ok((file.stamp, acl));
    }

    Err(PlacementError::Changing.into())
}

/// Load the ACL tree, reusing the last parsed copy while the file's revision [`Stamp`] is
/// unchanged. Derives the cached stamp directly from the opened file descriptor (or `ENOENT` on
/// open) so `Missing` can never be paired with content read from a briefly present file.
fn cached_acl() -> Result<(Stamp, Arc<AclTree>), Error> {
    static CACHE: RwLock<Option<(Stamp, Arc<AclTree>)>> = RwLock::new(None);
    let current = acl_revision();
    if current.cacheable() {
        if let Some((revision, acl)) = CACHE.read().unwrap().as_ref() {
            if *revision == current {
                return Ok((current, Arc::clone(acl)));
            }
        }
    }

    let (stamp, acl) = read_uncached_acl()?;
    if stamp.cacheable() {
        *CACHE.write().unwrap() = Some((stamp.clone(), Arc::clone(&acl)));
    }
    Ok((stamp, acl))
}

/// One ACL and the placement of remotes and folders at the time of the check. Later edits do
/// not affect this snapshot. Checks outside the inventory can use the ACL even if placement failed.
pub struct PlacementPermissions {
    acl: Arc<AclTree>,
    placement: Result<Arc<PlacementIndex>, PlacementError>,
}

impl PlacementPermissions {
    /// Read placement while the ACL is unchanged so an old grant cannot apply to a new move.
    pub fn new(app: &PdmApplication) -> Result<Arc<Self>, Error> {
        let mut attempts = 0;
        loop {
            attempts += 1;
            let (revision, acl) = cached_acl()?;
            let placement = app.placement();
            if acl_revision() == revision {
                return Ok(Arc::new(Self { acl, placement }));
            }

            if attempts == 3 {
                // Login and local privilege checks only need the ACL.
                return Ok(Arc::new(Self {
                    acl,
                    placement: Err(PlacementError::Changing),
                }));
            }
        }
    }

    pub(super) fn loaded(app: &PdmApplication) -> Result<Arc<Self>, Error> {
        for _ in 0..3 {
            let (revision, acl) = read_uncached_acl()?;
            let index = PlacementIndex::load(app.product_config(), app.remote_config());
            if acl_revision() == revision {
                return Ok(Arc::new(Self {
                    acl,
                    placement: Ok(Arc::new(index)),
                }));
            }
        }
        Err(PlacementError::Changing.into())
    }

    /// No privileges and no placement, for evaluations that must not depend on either.
    #[cfg(test)]
    pub(crate) fn none() -> Arc<Self> {
        let index = PlacementIndex::new(
            Err(anyhow::format_err!("no remotes")),
            Err(anyhow::format_err!("no folders")),
        );
        Arc::new(Self {
            acl: Arc::new(AclTree::new()),
            placement: Ok(Arc::new(index)),
        })
    }

    /// Return the placement index paired with this snapshot.
    ///
    /// Note that `Ok(index)` only guarantees the index was paired with the ACL; individual sources
    /// inside it ([`PlacementIndex::remotes`] and [`PlacementIndex::folders`]) may still report
    /// errors if their underlying configuration files are invalid or unavailable.
    pub fn placement(&self) -> Result<&PlacementIndex, PlacementError> {
        self.placement.as_deref().map_err(|err| *err)
    }

    fn remote_config(&self) -> Result<&(SectionConfigData<Remote>, ConfigDigest), PlacementError> {
        self.placement()?.remotes()
    }

    pub fn lookup_privs(&self, auth: &Authid, path: &[&str]) -> u64 {
        self.lookup_privs_details(auth, path).0
    }

    pub fn lookup_privs_details(&self, auth: &Authid, path: &[&str]) -> (u64, u64) {
        self.evaluate(auth, &acl_path_components(path), false)
    }

    /// Effective mask on a child without an ACL of its own. A leaf-only ACL no longer applies.
    pub fn child_privs(&self, auth: &Authid, path: &[&str]) -> u64 {
        self.evaluate(auth, &acl_path_components(path), true).0
    }

    #[allow(clippy::disallowed_methods)]
    fn evaluate(&self, auth: &Authid, path: &[&str], child: bool) -> (u64, u64) {
        let acl = self.acl.as_ref();
        if AccessControlConfig.is_superuser(auth) {
            return AclTree::lookup_privs_on_walk(auth, [], None);
        }
        let folder;
        let (home, suffix) = match path {
            ["folder", names @ ..] if !child && !names.is_empty() => {
                folder = names.join("/");
                let index = self.placement().and_then(|index| index.folders());
                if !index.is_ok_and(|(tree, _)| tree.contains(&folder)) {
                    return (0, 0);
                }
                (Some(folder.as_str()), &[][..])
            }
            ["folder", ..] => return (0, 0),
            ["resource", remote, ..] => match self.placement().and_then(|index| index.home(remote))
            {
                Ok(Home::Unfiled) => (None, path),
                Ok(Home::Filed(home)) => (Some(home), &path[1..]),
                Ok(Home::Unknown) | Err(_) => return (0, 0),
            },
            _ => (None, path),
        };
        if home.is_none() && !child {
            return acl.lookup_privs_details(auth, path);
        }
        let mut walk = vec![Some(&acl.root)];
        let mut parent = Some(&acl.root);
        if let Some(home) = home {
            parent = acl.node(&["resource"]);
            walk.push(parent);
            let mut node = acl.node(&["folder"]);
            for name in home.split('/') {
                node = node.and_then(|node| node.children.get(name));
                walk.push(node);
            }
        }
        for name in suffix {
            parent = parent.and_then(|node| node.children.get(*name));
            walk.push(parent);
        }
        // Pop before flattening: a missing object does not turn its nearest ancestor into a leaf.
        let object = if child { None } else { walk.pop().flatten() };
        AclTree::lookup_privs_on_walk(auth, walk.into_iter().flatten(), object)
    }

    pub fn check_privs(
        &self,
        auth: &Authid,
        path: &[&str],
        required: u64,
        partial: bool,
    ) -> Result<(), Error> {
        acl::check_privs_mask(self.lookup_privs(auth, path), path, required, partial)
            .map_err(|err| http_err!(FORBIDDEN, "{err}"))
    }

    fn change_points(&self, auth: &Authid, path: &[&str]) -> Result<Vec<String>, Error> {
        let mut candidates = self.acl.get_child_paths(auth, path)?;
        if auth.is_token() {
            candidates.extend(
                self.acl
                    .get_child_paths(&auth.user().clone().into(), path)?,
            );
        }
        Ok(candidates)
    }

    fn children_mask(&self, auth: &Authid, path: &[&str]) -> Result<u64, Error> {
        let mut mask = self.child_privs(auth, path);
        for candidate in self.change_points(auth, path)? {
            let path = acl::split_acl_path(&candidate);
            mask |= self.lookup_privs(auth, &path) | self.child_privs(auth, &path);
        }
        Ok(mask)
    }

    /// Privileges granted somewhere below `path`, excluding grants confined to `path` itself. A
    /// placement source that cannot be read leaves out the part of the subtree it decides. The
    /// search over remotes stops once the mask has all `wanted` privileges.
    pub(super) fn below_mask(
        &self,
        auth: &Authid,
        path: &[&str],
        wanted: u64,
    ) -> Result<Below, Error> {
        let unknown = |err| Ok((0, Some(err)));
        match path {
            ["resource"] => {
                let remotes = match self.remote_config() {
                    Ok((remotes, _)) => remotes,
                    Err(err) => return unknown(err),
                };
                // Every configured remote has its own walk, only an empty fleet uses the default.
                if remotes.is_empty() {
                    return Ok((self.child_privs(auth, path), None));
                }
                let mut below = (0, None);
                for id in remotes.keys() {
                    let remote = ["resource", id.as_str()];
                    let (mask, missing) = self.below_mask(auth, &remote, wanted)?;
                    below.0 |= self.lookup_privs(auth, &remote) | mask;
                    below.1 = below.1.or(missing);
                    if below.0 & wanted == wanted {
                        break;
                    }
                }
                Ok(below)
            }
            ["resource", id, ..] => match self.placement().and_then(|index| index.home(id)) {
                Ok(Home::Unknown) => Ok((0, None)),
                Ok(Home::Unfiled | Home::Filed(_)) => Ok((self.children_mask(auth, path)?, None)),
                Err(err) => unknown(err),
            },
            ["folder", names @ ..] => match self.placement().and_then(|index| index.folders()) {
                Ok((tree, _)) => {
                    let folder = names.join("/");
                    let below = tree
                        .paths()
                        .filter(|path| folder.is_empty() || folder_is_below(&folder, path));
                    let mask = below.fold(0, |mask, path| {
                        mask | self.lookup_privs(auth, &["folder", path])
                    });
                    Ok((mask, None))
                }
                Err(err) => unknown(err),
            },
            _ => Ok((self.children_mask(auth, path)?, None)),
        }
    }

    pub fn any_privs_below(
        &self,
        auth: &Authid,
        path: &[&str],
        required: u64,
    ) -> Result<bool, Error> {
        match self.below_mask(auth, &acl_path_components(path), required)? {
            (mask, Some(err)) if mask & required == 0 => Err(err.into()),
            (mask, _) => Ok(mask & required != 0),
        }
    }
}

/// Serializes changes to folder and remote placement against concurrent folder removal, remote
/// edits, and permission reviews.
///
/// Dereferences to the caller's privileges, evaluated against the locked configuration.
pub(crate) struct LockedPlacement {
    access: Access,
    folders: ApiLockGuard,
    _remotes: Option<ApiLockGuard>,
    changing: Vec<(String, ApiLockGuard)>,
}

/// Remote moves prepared by [`LockedPlacement::move_remotes`], to log once saved.
pub(crate) struct Moves {
    caller: Authid,
    folder: Option<String>,
    moved: Vec<(String, Option<String>)>,
}

impl Moves {
    pub fn is_empty(&self) -> bool {
        self.moved.is_empty()
    }

    pub fn log(&self) {
        let target = self.folder.as_deref().unwrap_or("/");
        for (id, previous) in &self.moved {
            log::info!(
                "{} moved remote '{id}' from '{}' to '{target}'",
                self.caller,
                previous.as_deref().unwrap_or("/"),
            );
        }
    }
}

impl LockedPlacement {
    pub fn new(app: &PdmApplication, caller: Authid) -> Result<Self, Error> {
        Self::lock(app, caller, None)
    }

    /// Also lock the remote configuration, before the folders as the lock order requires.
    pub fn with_remotes(app: &PdmApplication, caller: Authid) -> Result<Self, Error> {
        let remotes = app.remote_config().lock()?;
        Self::lock(app, caller, Some(remotes))
    }

    /// Lock changes of the remotes `ids`, then the configuration like [`Self::with_remotes`]. Each
    /// remote is locked once and in a fixed order, so that callers locking several cannot
    /// deadlock. Refused unless each remote exists and the caller may modify it.
    ///
    /// Blocks while waiting for per-remote and configuration locks; async handlers should call
    /// this on a blocking thread.
    pub fn changing_remotes<'a>(
        app: &PdmApplication,
        caller: Authid,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, Error> {
        let ids = BTreeSet::from_iter(ids);
        // Check existence before creating per-ID lock files so nonexistent IDs leave no
        // `.remote-<id>.lock` files behind; re-check after taking all locks below.
        if !ids.is_empty() {
            let _remotes = app.remote_config().lock()?;
            let (existing, _) = app.remote_config().read().map_err(|err| {
                log::error!("remotes.cfg: {err:#}");
                PlacementError::Remotes
            })?;
            for id in &ids {
                if !existing.contains_key(*id) {
                    http_bail!(NOT_FOUND, "no such remote '{id}'");
                }
            }
        }
        let changing = ids
            .into_iter()
            .map(|id| Ok((id.to_string(), app.remote_config().lock_remote(id)?)))
            .collect::<Result<_, Error>>()?;
        let locked = Self {
            changing,
            ..Self::with_remotes(app, caller)?
        };
        for (id, _) in &locked.changing {
            if !locked.remotes()?.contains_key(id) {
                http_bail!(NOT_FOUND, "no such remote '{id}'");
            }
            locked.check(&["resource", id], PRIV_RESOURCE_MODIFY)?;
        }
        Ok(locked)
    }

    fn lock(
        app: &PdmApplication,
        caller: Authid,
        remotes: Option<ApiLockGuard>,
    ) -> Result<Self, Error> {
        let folders = pdm_config::folders::lock_config(app.product_config())?;
        Ok(Self {
            access: Access::loaded(caller, app)?,
            folders,
            _remotes: remotes,
            changing: Vec::new(),
        })
    }

    pub fn into_guard(self) -> ApiLockGuard {
        self.folders
    }

    pub fn check_home_change(&self, destination: Option<&str>) -> Result<(), Error> {
        self.require_access_admin()?;
        if let Some(folder) = destination {
            self.require_folder(folder)?;
        }
        Ok(())
    }

    /// Refuse a move with 409 Conflict if `reviewed` was given and does not match the `current`
    /// revision of `what`.
    pub fn check_reviewed(
        current: &ConfigDigest,
        reviewed: Option<&ConfigDigest>,
        what: &str,
    ) -> Result<(), Error> {
        if let Some(reviewed) = reviewed {
            if current != reviewed {
                http_bail!(CONFLICT, "{what} changed since the move was reviewed");
            }
        }
        Ok(())
    }

    /// Move the remotes locked for a change into `folder`, or out of their folder with `None`, in
    /// `remotes` as read under this lock. Refused if a remote moves and the access control list
    /// changed since `reviewed`, the revision against which the caller reviewed the moves.
    pub fn move_remotes(
        &self,
        remotes: &mut SectionConfigData<Remote>,
        folder: Option<&str>,
        reviewed: Option<&ConfigDigest>,
    ) -> Result<Moves, Error> {
        self.check_home_change(folder)?;
        let mut moved = Vec::new();
        for (id, _) in &self.changing {
            let Some(entry) = remotes.get_mut(id) else {
                http_bail!(NOT_FOUND, "no such remote '{id}'");
            };
            if entry.folder.as_deref() != folder {
                let previous = std::mem::replace(&mut entry.folder, folder.map(str::to_string));
                moved.push((id.clone(), previous));
            }
        }
        // Folder grants are only added under the folder lock held here, so the reviewed changes of
        // inherited permissions are the ones the moves make. Deleting a user or token removes its
        // entries under the ACL lock alone, which affects only the deleted auth ID.
        if !moved.is_empty() {
            Self::check_reviewed(&acl::config()?.1, reviewed, "permissions")?;
        }
        Ok(Moves {
            caller: self.auth_id().clone(),
            folder: folder.map(str::to_string),
            moved,
        })
    }
}

impl Deref for LockedPlacement {
    type Target = Access;

    fn deref(&self) -> &Access {
        &self.access
    }
}

impl UserInformation for PlacementPermissions {
    fn is_superuser(&self, id: &str) -> bool {
        id.parse()
            .is_ok_and(|auth| AccessControlConfig.is_superuser(&auth))
    }

    fn is_group_member(&self, id: &str, group: &str) -> bool {
        id.parse()
            .is_ok_and(|user| AccessControlConfig.is_group_member(&user, group))
    }

    fn lookup_privs(&self, id: &str, path: &[&str]) -> u64 {
        id.parse().map_or(0, |auth| self.lookup_privs(&auth, path))
    }
}
