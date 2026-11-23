use std::collections::BTreeMap;
use std::rc::Rc;

use pdm_api_types::folders::{FolderListEntry, folder_ancestry, folder_name, folder_parent};
use pdm_api_types::remotes::{Remote, RemoteType};
use pwt::prelude::*;
use serde::{Deserialize, Serialize};

use crate::RemoteListCacheEntry;

mod inventory;
mod summary;
pub(crate) use inventory::{FolderInventory, FolderUnavailable};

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

/// The folder whose page shows a component, which limits its data to that folder's subtree.
#[derive(Clone, PartialEq)]
pub(crate) struct FolderScope(String);

impl FolderScope {
    pub(crate) fn of<C: Component>(link: &yew::html::Scope<C>) -> Option<String> {
        link.context::<Self>(Callback::noop())
            .map(|(scope, _)| scope.0)
    }
}

/// The folders and remotes visible to the session, as listed by the server.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogData {
    folders: Vec<FolderListEntry>,
    remotes: Vec<RemoteListCacheEntry>,
}

impl CatalogData {
    pub fn new(folders: Vec<FolderListEntry>, remotes: &[Remote]) -> Self {
        let remotes = remotes
            .iter()
            .map(|r| RemoteListCacheEntry {
                id: r.id.clone(),
                ty: r.ty,
                folder: r.folder.clone(),
                disabled: r.is_disabled(),
            })
            .collect();
        Self { folders, remotes }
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
    pub fn chain(&self) -> impl Iterator<Item = &str> {
        folder_ancestry(self.path())
    }

    /// The number of levels from the top level down to this folder.
    pub fn depth(&self) -> usize {
        self.chain().count()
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
        format!("/folder/{}", self.path())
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
    children: BTreeMap<Option<String>, Vec<String>>,
    remotes: Vec<RemoteListCacheEntry>,
}

impl From<&CatalogData> for CatalogIndex {
    fn from(data: &CatalogData) -> Self {
        let mut index = Self {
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
        // in path order, which lists the subfolders of a folder by name
        for path in index.folders.keys() {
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
}
