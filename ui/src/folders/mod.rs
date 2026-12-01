use std::collections::BTreeMap;
use std::rc::Rc;

use pdm_api_types::folders::{
    FolderListEntry, folder_acl_path, folder_ancestry, folder_name, folder_order, folder_parent,
};
use pdm_api_types::remotes::{ListedRemote, RemoteType};
use pdm_api_types::{PRIV_ACCESS_MODIFY, PRIV_RESOURCE_MODIFY};
use pdm_client::ConfigDigest;
use proxmox_yew_comp::AclContext;
use pwt::prelude::*;
use serde::{Deserialize, Serialize};

use crate::RemoteListCacheEntry;

mod filing;
mod inventory;
mod manager;
mod placement;
mod review;
mod summary;
pub(crate) use filing::{
    MoveTarget, RemoteFolder, add_existing_dialog, has_filing_candidates, move_dialog,
};
pub(crate) use inventory::{FolderInventory, FolderUnavailable};
pub(crate) use manager::FolderManager;
pub(crate) use placement::{FolderPath, Placement, PlacementField};

const ROUTE_PREFIX: &str = "folder:";

/// The main menu route of the page of folder `path`. The route separates its tab with a slash, so
/// a colon, which a path segment cannot contain, takes its place between the segments.
pub(crate) fn folder_route(path: &str) -> String {
    format!("{ROUTE_PREFIX}{}", path.replace('/', ":"))
}

/// The folder path of a main menu route to a folder page.
pub(crate) fn folder_route_path(route: &str) -> Option<String> {
    route
        .strip_prefix(ROUTE_PREFIX)
        .map(|path| path.replace(':', "/"))
}

/// The path of folder `name` in `parent`, an empty parent being the top level.
pub(crate) fn join_path(parent: &str, name: &str) -> String {
    match parent {
        "" => name.to_owned(),
        parent => format!("{parent}/{name}"),
    }
}

/// Whether `acl` allows filing or moving remotes between folders.
pub(crate) fn may_file(acl: &AclContext) -> bool {
    acl.check_privs(&["access", "acl"], PRIV_ACCESS_MODIFY)
}

/// Whether `acl` allows moving `remote` and `catalog` has any folder to move it to or from.
pub(crate) fn may_move_remote(catalog: &FolderCatalog, acl: &AclContext, remote: &str) -> bool {
    catalog.folders().next().is_some()
        && may_file(acl)
        && acl.check_privs(&["resource", remote], PRIV_RESOURCE_MODIFY)
}

/// The folder whose page shows a component, which limits its data to that folder's subtree.
#[derive(Clone, PartialEq)]
pub(crate) struct FolderScope(String);

impl FolderScope {
    pub(crate) fn of<C: Component>(link: &yew::html::Scope<C>) -> Option<String> {
        link.context::<Self>(Callback::noop())
            .map(|(scope, _)| scope.0)
    }
}

/// The folders and remotes visible to the session, as listed by the server, with the revision of
/// the folder configuration that folder administrators get.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogData {
    folders: Vec<FolderListEntry>,
    #[serde(default)]
    digest: Option<ConfigDigest>,
    remotes: Vec<RemoteListCacheEntry>,
}

impl CatalogData {
    pub fn new(
        folders: Vec<FolderListEntry>,
        digest: Option<ConfigDigest>,
        remotes: &[ListedRemote],
    ) -> Self {
        let remotes = remotes.iter().map(RemoteListCacheEntry::from).collect();
        Self {
            folders,
            digest,
            remotes,
        }
    }
}

/// The last catalog of one user, so that a reload starts with the navigation in place.
#[derive(Default, Serialize, Deserialize)]
pub struct CatalogCache {
    owner: String,
    data: Option<CatalogData>,
}

impl CatalogCache {
    pub fn new(owner: String, data: CatalogData) -> Self {
        Self {
            owner,
            data: Some(data),
        }
    }

    pub fn for_user(&self, user: &str) -> Option<&CatalogData> {
        self.data.as_ref().filter(|_| self.owner == user)
    }
}

/// How current the catalog is. Unlike a [`crate::LoadResult`], it tells a cached catalog, which is
/// shown but not used to change placements, from one the server confirmed.
#[derive(Clone, Default, PartialEq)]
pub enum CatalogStatus {
    #[default]
    Loading,
    Cached,
    Ready,
    Failed {
        folders: Option<String>,
        remotes: Option<String>,
    },
}

/// A folder in the catalog, with the remotes filed in its subtree.
#[derive(Clone, PartialEq)]
pub struct CatalogFolder {
    entry: FolderListEntry,
    pve: usize,
    pbs: usize,
}

impl CatalogFolder {
    /// The path of the folder, which identifies it.
    pub fn path(&self) -> &str {
        &self.entry.folder.path
    }

    /// The last segment of the path.
    pub fn name(&self) -> &str {
        folder_name(self.path())
    }

    pub fn parent(&self) -> Option<&str> {
        folder_parent(self.path())
    }

    pub fn comment(&self) -> Option<&str> {
        self.entry.folder.comment.as_deref()
    }

    /// Whether the caller may read the folder: access administrators and auditors of the folder
    /// get it in full, everyone else only as an ancestor of a folder they may read.
    pub fn openable(&self) -> bool {
        !self.entry.ancestor_only
    }

    /// The paths from the top-level folder down to this folder.
    pub fn ancestry(&self) -> impl Iterator<Item = &str> {
        folder_ancestry(self.path())
    }

    /// The number of levels from the top level down to this folder.
    pub fn depth(&self) -> usize {
        self.ancestry().count()
    }

    /// The main menu route of the folder page.
    pub fn route(&self) -> String {
        folder_route(self.path())
    }

    /// The link to the folder page.
    pub fn href(&self) -> String {
        format!("#/{}", self.route())
    }

    pub fn acl_path(&self) -> String {
        folder_acl_path(self.path())
    }

    pub fn pve_remotes(&self) -> usize {
        self.pve
    }

    pub fn pbs_remotes(&self) -> usize {
        self.pbs
    }

    pub fn remote_count(&self) -> usize {
        self.pve + self.pbs
    }
}

#[derive(Default, PartialEq)]
struct CatalogIndex {
    folders: BTreeMap<String, CatalogFolder>,
    /// The paths in tree order.
    order: Vec<String>,
    children: BTreeMap<Option<String>, Vec<String>>,
    digest: Option<ConfigDigest>,
    remotes: Vec<RemoteListCacheEntry>,
}

impl From<&CatalogData> for CatalogIndex {
    fn from(data: &CatalogData) -> Self {
        let mut index = Self {
            digest: data.digest.clone(),
            remotes: data.remotes.clone(),
            ..Default::default()
        };
        for entry in &data.folders {
            let folder = CatalogFolder {
                entry: entry.clone(),
                pve: 0,
                pbs: 0,
            };
            index.folders.insert(folder.path().to_owned(), folder);
        }
        index.order = index.folders.keys().cloned().collect();
        index.order.sort_by(|a, b| folder_order(a, b));
        for path in &index.order {
            let parent = folder_parent(path).map(str::to_owned);
            index.children.entry(parent).or_default().push(path.clone());
        }
        for remote in &data.remotes {
            let Some(home) = remote.folder.as_deref() else {
                continue;
            };
            if !index.folders.contains_key(home) {
                continue;
            }
            for path in folder_ancestry(home) {
                if let Some(folder) = index.folders.get_mut(path) {
                    match remote.ty {
                        RemoteType::Pve => folder.pve += 1,
                        RemoteType::Pbs => folder.pbs += 1,
                    }
                }
            }
        }
        index
    }
}

/// The folders and remotes of the session, with a callback that polls them again after a change.
#[derive(Clone, Default, PartialEq)]
pub struct FolderCatalog {
    index: Rc<CatalogIndex>,
    status: CatalogStatus,
    refresh: Callback<()>,
}

impl FolderCatalog {
    pub fn new(refresh: Callback<()>) -> Self {
        Self {
            refresh,
            ..Default::default()
        }
    }

    pub(crate) fn get<C: Component>(link: &yew::html::Scope<C>) -> Self {
        link.context::<Self>(Callback::noop())
            .map(|(catalog, _)| catalog)
            .unwrap_or_default()
    }

    /// Drop the catalog of the previous session.
    pub fn reset(&mut self) {
        *self = Self::new(self.refresh.clone());
    }

    /// Set the status, and replace the catalog if `data` is given. A failed poll keeps the last
    /// catalog.
    pub fn update(&mut self, data: Option<&CatalogData>, status: CatalogStatus) {
        if let Some(data) = data {
            self.index = Rc::new(data.into());
        }
        self.status = status;
    }

    pub fn status(&self) -> &CatalogStatus {
        &self.status
    }

    /// Whether the server confirmed the catalog with the last poll.
    pub fn is_ready(&self) -> bool {
        matches!(self.status, CatalogStatus::Ready)
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.status, CatalogStatus::Loading)
    }

    pub fn refresh(&self) {
        self.refresh.emit(());
    }

    pub fn folder(&self, path: &str) -> Option<&CatalogFolder> {
        self.index.folders.get(path)
    }

    /// The folders in tree order.
    pub fn folders(&self) -> impl Iterator<Item = &CatalogFolder> {
        self.index
            .order
            .iter()
            .map(|path| &self.index.folders[path])
    }

    /// The revision of the folder configuration, for folder administrators only.
    pub fn digest(&self) -> Option<&ConfigDigest> {
        self.index.digest.as_ref()
    }

    /// Whether the catalog is server-confirmed and carries the folder digest that only access
    /// administrators receive, ensuring its folder tree is complete and its remote homes were not
    /// redacted for lack of `Access.Modify`.
    pub fn is_complete(&self) -> bool {
        self.is_ready() && self.digest().is_some()
    }

    /// The direct subfolders of `parent`, or the top-level folders, by name.
    pub fn subfolders(&self, parent: Option<&str>) -> impl Iterator<Item = &CatalogFolder> {
        self.index
            .children
            .get(&parent.map(str::to_owned))
            .into_iter()
            .flatten()
            .map(|path| &self.index.folders[path])
    }

    pub fn remotes(&self) -> &[RemoteListCacheEntry] {
        &self.index.remotes
    }

    pub fn openable(&self, path: &str) -> bool {
        self.folder(path).is_some_and(CatalogFolder::openable)
    }

    pub fn indicator(&self) -> Option<Html> {
        let (icon, text) = match &self.status {
            CatalogStatus::Loading => ("fa fa-refresh fa-spin", tr!("Loading remotes...")),
            CatalogStatus::Ready | CatalogStatus::Cached => return None,
            CatalogStatus::Failed { folders, remotes } => (
                "fa fa-exclamation-triangle pwt-color-warning",
                tr!(
                    "Remote list not updated: {0}",
                    folders
                        .iter()
                        .chain(remotes)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            ),
        };
        Some(html! { <span role="img" class={icon} title={text.clone()} aria-label={text}/> })
    }
}

#[derive(Properties, PartialEq)]
pub struct CatalogProviderProps {
    pub catalog: FolderCatalog,
    #[prop_or_default]
    pub children: Html,
}

/// Provides the catalog to the session. Placement decides which grants apply, so a refresh after
/// a placement change also reloads the permissions.
#[function_component]
pub fn CatalogProvider(props: &CatalogProviderProps) -> Html {
    let permissions = use_context::<crate::PermissionStatus>();
    let catalog = use_memo(
        (props.catalog.clone(), permissions),
        |(catalog, permissions)| {
            let mut catalog = catalog.clone();
            if let Some(permissions) = permissions.clone() {
                let poll = catalog.refresh.clone();
                catalog.refresh = Callback::from(move |()| {
                    poll.emit(());
                    permissions.refresh();
                });
            }
            catalog
        },
    );
    html! {
        <ContextProvider<FolderCatalog> context={(*catalog).clone()}>
            {props.children.clone()}
        </ContextProvider<FolderCatalog>>
    }
}

#[cfg(test)]
pub(crate) fn test_catalog(data: serde_json::Value) -> FolderCatalog {
    let mut catalog = FolderCatalog::default();
    let data: CatalogData = serde_json::from_value(data).unwrap();
    catalog.update(Some(&data), CatalogStatus::Ready);
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cached_placement_belongs_to_one_identity() {
        let data = serde_json::from_value(json!({
            "folders": [{"folder": "site", "ancestor-only": false}],
            "remotes": [{"id": "pve", "ty": "pve", "folder": "site"}],
        }))
        .unwrap();
        let cache = CatalogCache::new("alice@pam".into(), data);
        assert!(cache.for_user("bob@pam").is_none());
        assert!(cache.for_user("alice@pam").is_some());
    }

    #[test]
    fn failed_poll_does_not_replace_the_last_placement() {
        let mut catalog = FolderCatalog::default();
        let fail = CatalogStatus::Failed {
            folders: Some("read error".into()),
            remotes: None,
        };
        catalog.update(None, fail.clone());
        assert!(matches!(catalog.status(), CatalogStatus::Failed { .. }));
        let data = serde_json::from_value(json!({
            "folders": [
                {"folder": "eu", "ancestor-only": true},
                {"folder": "eu/at", "ancestor-only": false},
            ],
            "remotes": [
                {"id": "pve", "ty": "pve", "folder": "eu/at"},
                {"id": "pbs", "ty": "pbs", "folder": "eu", "disabled": true},
            ],
        }))
        .unwrap();
        catalog.update(Some(&data), CatalogStatus::Ready);
        let index = catalog.index.clone();
        let at = catalog.folder("eu/at").unwrap();
        assert_eq!((at.name(), at.parent(), at.depth()), ("at", Some("eu"), 2));
        let eu = catalog.folder("eu").unwrap();
        assert_eq!((eu.pve_remotes(), eu.pbs_remotes()), (1, 1));
        assert_eq!(catalog.subfolders(Some("eu")).count(), 1);
        catalog.update(None, fail);
        assert!(Rc::ptr_eq(&index, &catalog.index));
        catalog.update(None, CatalogStatus::Ready);
        assert!(catalog.is_ready());
    }

    #[test]
    fn routes_keep_folder_paths_apart() {
        let route = folder_route("europe/austria/vienna");
        assert_eq!(route, "folder:europe:austria:vienna");
        assert_eq!(
            folder_route_path(&route).as_deref(),
            Some("europe/austria/vienna")
        );
        assert_ne!(folder_route("vienna/test"), folder_route("berlin/test"));
        assert_eq!(folder_route_path("remote-vienna"), None);
    }

    #[test]
    fn folders_list_as_a_tree() {
        let catalog = test_catalog(json!({
            "folders": [
                {"folder": "europe", "ancestor-only": false},
                {"folder": "europe-west", "ancestor-only": false},
                {"folder": "europe.x", "ancestor-only": false},
                {"folder": "europe/austria", "ancestor-only": false},
            ],
            "remotes": [],
        }));
        let paths: Vec<_> = catalog.folders().map(CatalogFolder::path).collect();
        assert_eq!(
            paths,
            ["europe", "europe/austria", "europe-west", "europe.x"]
        );
        assert_eq!(join_path("", "eu"), "eu");
        assert_eq!(join_path("eu", "at"), "eu/at");
    }

    #[test]
    fn redacted_catalog_without_digest_is_not_complete() {
        let pre_admin = test_catalog(json!({
            "folders": [{"folder": "eu", "ancestor-only": false}],
            "remotes": [{"id": "pve-a", "ty": "pve"}],
        }));
        assert!(pre_admin.is_ready());
        assert!(!pre_admin.is_complete());

        let admin = test_catalog(json!({
            "folders": [{"folder": "eu", "ancestor-only": false}],
            "digest": "abc123",
            "remotes": [{"id": "pve-a", "ty": "pve"}],
        }));
        assert!(admin.is_complete());
    }
}
