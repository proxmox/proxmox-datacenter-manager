//! Streaming snapshot listing.

use std::cmp::{Ordering, Reverse};
use std::collections::HashSet;
use std::rc::Rc;

use anyhow::{Error, bail, format_err};
use gloo_timers::callback::{Interval, Timeout};
use js_sys::Date;
use proxmox_human_byte::HumanByte;
use proxmox_yew_comp::Status;
use proxmox_yew_comp::utils::render_epoch;
use pwt::css::{AlignItems, FontColor, Opacity, TextTruncate};
use yew::virtual_dom::{Key, VComp, VNode};
use yew::{AttrValue, Properties, html};

use pwt::prelude::Context as PwtContext;
use pwt::prelude::{Component, Html, tr};
use pwt::props::{
    ContainerBuilder, CssBorderBuilder, CssPaddingBuilder, ExtractPrimaryKey, FieldBuilder,
    WidgetBuilder, WidgetStyleBuilder,
};
use pwt::state::{KeyedSlabTreeNodeMut, KeyedSlabTreeNodeRef, Selection, TreeStore};
use pwt::widget::data_table::{
    DataTable, DataTableCellRenderArgs, DataTableColumn, DataTableHeader,
};
use pwt::widget::form::Field;
use pwt::widget::{Column, Container, Fa, Progress, Row, Toolbar, Tooltip, Trigger, error_message};
use pwt::{AsyncPool, css};

use pbs_api_types::percent_encoding::percent_encode_component;
use pbs_api_types::{
    BackupContent, BackupDir, BackupGroup, BackupNamespace, BackupType, CryptMode, Fingerprint,
    NamespaceListItem, SnapshotListItem, SnapshotVerifyState, VerifyState,
};

use proxmox_yew_comp::http_stream::Stream;

use crate::locale_compare;
use crate::renderer::{lines, render_tree_column};

/// How long the filter waits for more input before it applies.
const FILTER_DELAY_MS: u32 = 300;
/// As in Proxmox Backup Server, a single character would match almost everything.
const FILTER_MIN_LENGTH: usize = 2;

#[derive(Clone, PartialEq, Properties)]
pub struct SnapshotList {
    remote: String,
    datastore: String,
}

impl SnapshotList {
    pub fn new(remote: String, datastore: String) -> Self {
        yew::props!(Self { remote, datastore })
    }
}

impl From<SnapshotList> for VNode {
    fn from(val: SnapshotList) -> Self {
        let comp = VComp::new::<SnapshotListComp>(Rc::new(val), None);
        VNode::from(comp)
    }
}

#[derive(PartialEq, Clone, Default, Debug)]
struct SnapshotVerifyCount {
    ok: u32,
    failed: u32,
    none: u32,
    outdated: u32,
}

impl SnapshotVerifyCount {
    fn add(&mut self, verification: Option<&SnapshotVerifyState>, now: i64) {
        match verification {
            Some(state) => {
                // like Proxmox Backup Server, count every state but ok as failed
                match state.state {
                    VerifyState::Ok => self.ok += 1,
                    _ => self.failed += 1,
                }
                if verification_outdated(state.upid.starttime, now) {
                    self.outdated += 1;
                }
            }
            None => self.none += 1,
        }
    }

    fn total(&self) -> u32 {
        self.ok + self.failed + self.none
    }
}

/// How far the snapshots of a namespace are loaded. A namespace loads them the first time it is
/// expanded, so that a datastore with many namespaces does not list all its snapshots at once.
#[derive(PartialEq, Clone)]
enum LoadState {
    NotLoaded,
    Loading,
    Loaded,
    /// Expanding the namespace again once it was collapsed retries the load.
    Failed {
        error: String,
        collapsed: bool,
    },
}

#[derive(PartialEq, Clone)]
struct NamespaceEntry {
    ns: Rc<BackupNamespace>,
    /// The name relative to the namespace above it in the tree, which is the parent namespace
    /// unless the remote does not let us see that one.
    name: String,
    state: LoadState,
    /// The verification of the snapshots directly in the namespace.
    verify: SnapshotVerifyCount,
}

/// The encryption of a snapshot or a group, summed up from its files or snapshots.
#[derive(PartialEq, Clone, Copy, Debug)]
enum Encryption {
    None,
    Mixed,
    Signed,
    Encrypted,
}

#[derive(PartialEq, Clone, Default)]
struct EncryptionCount {
    total: u32,
    none: u32,
    mixed: u32,
    signed: u32,
    encrypted: u32,
}

impl EncryptionCount {
    fn add(&mut self, encryption: Encryption) {
        self.total += 1;
        match encryption {
            Encryption::None => self.none += 1,
            Encryption::Mixed => self.mixed += 1,
            Encryption::Signed => self.signed += 1,
            Encryption::Encrypted => self.encrypted += 1,
        }
    }

    /// The sum as Proxmox Backup Server makes it.
    fn encryption(&self) -> Encryption {
        if self.mixed > 0 {
            Encryption::Mixed
        } else if self.encrypted > 0 && self.encrypted == self.total {
            Encryption::Encrypted
        } else if self.signed > 0 && self.signed == self.total {
            Encryption::Signed
        } else if self.signed + self.encrypted == 0 {
            Encryption::None
        } else {
            Encryption::Mixed
        }
    }
}

fn file_encryption(file: &BackupContent) -> Option<Encryption> {
    match file.crypt_mode {
        Some(CryptMode::None) => Some(Encryption::None),
        Some(CryptMode::SignOnly) => Some(Encryption::Signed),
        Some(CryptMode::Encrypt) => Some(Encryption::Encrypted),
        _ => None,
    }
}

fn snapshot_encryption(snapshot: &SnapshotListItem) -> Encryption {
    let mut count = EncryptionCount::default();
    for file in &snapshot.files {
        // the index is never encrypted
        if file.filename == "index.json.blob" {
            continue;
        }
        // as in Proxmox Backup Server, a file without a known mode does not count
        if let Some(encryption) = file_encryption(file) {
            count.add(encryption);
        }
    }
    count.encryption()
}

#[derive(PartialEq, Clone)]
struct GroupEntry {
    ns: Rc<BackupNamespace>,
    group: BackupGroup,
    verify: SnapshotVerifyCount,
    encryption: EncryptionCount,
    /// The newest finished snapshot, whose time, owner and comment the group shows, as in Proxmox
    /// Backup Server.
    latest: Option<SnapshotListItem>,
}

impl GroupEntry {
    fn add(&mut self, snapshot: &SnapshotListItem, now: i64) {
        self.verify.add(snapshot.verification.as_ref(), now);
        self.encryption.add(snapshot_encryption(snapshot));
        let newer = self
            .latest
            .as_ref()
            .is_none_or(|latest| snapshot.backup.time > latest.backup.time);
        if snapshot.size.is_some() && newer {
            self.latest = Some(snapshot.clone());
        }
    }
}

/// An archive of a snapshot, with the key that the snapshot was encrypted with.
#[derive(PartialEq, Clone)]
struct FileEntry {
    ns: Rc<BackupNamespace>,
    backup: BackupDir,
    fingerprint: Option<Fingerprint>,
    file: BackupContent,
}

#[derive(PartialEq, Clone)]
enum SnapshotTreeEntry {
    Namespace(NamespaceEntry),
    Group(GroupEntry),
    Snapshot(Rc<BackupNamespace>, SnapshotListItem),
    File(FileEntry),
}

impl SnapshotTreeEntry {
    /// The snapshot whose facts the row shows: the snapshot itself or the newest one of a group.
    fn snapshot(&self) -> Option<&SnapshotListItem> {
        match self {
            SnapshotTreeEntry::Group(entry) => entry.latest.as_ref(),
            SnapshotTreeEntry::Snapshot(_, snapshot) => Some(snapshot),
            SnapshotTreeEntry::Namespace(_) | SnapshotTreeEntry::File(_) => None,
        }
    }

    fn time(&self) -> Option<i64> {
        self.snapshot().map(|snapshot| snapshot.backup.time)
    }

    /// Like Proxmox Backup Server, a group has no size, as that of its newest snapshot would read
    /// as the size of the group.
    fn size(&self) -> Option<u64> {
        match self {
            SnapshotTreeEntry::Snapshot(_, snapshot) => snapshot.size,
            SnapshotTreeEntry::File(entry) => entry.file.size,
            _ => None,
        }
    }

    fn owner(&self) -> Option<String> {
        self.snapshot()
            .and_then(|snapshot| snapshot.owner.as_ref())
            .map(|owner| owner.to_string())
    }

    fn comment(&self) -> Option<&str> {
        self.snapshot()
            .and_then(|snapshot| snapshot.comment.as_deref())
    }

    /// Like Proxmox Backup Server, a snapshot that is not finished shows no encryption, nor does
    /// a group without a finished one.
    fn encryption(&self) -> Option<Encryption> {
        match self {
            SnapshotTreeEntry::Group(entry) => {
                entry.latest.as_ref()?;
                Some(entry.encryption.encryption())
            }
            SnapshotTreeEntry::Snapshot(_, snapshot) => {
                snapshot.size?;
                Some(snapshot_encryption(snapshot))
            }
            SnapshotTreeEntry::File(entry) => {
                entry.file.size?;
                file_encryption(&entry.file)
            }
            SnapshotTreeEntry::Namespace(_) => None,
        }
    }

    /// The sum of a group or of a namespace with snapshots of its own.
    /// Whether the name, owner or comment contains `text`, which is in lower case.
    fn matches(&self, text: &str) -> bool {
        let name = match self {
            SnapshotTreeEntry::Namespace(entry) => entry.ns.to_string(),
            SnapshotTreeEntry::Group(entry) => entry.group.to_string(),
            SnapshotTreeEntry::Snapshot(_, snapshot) => snapshot.backup.to_string(),
            SnapshotTreeEntry::File(entry) => entry.file.filename.clone(),
        };
        [Some(name), self.owner(), self.comment().map(String::from)]
            .into_iter()
            .flatten()
            .any(|value| value.to_lowercase().contains(text))
    }

    fn verify_count(&self) -> Option<&SnapshotVerifyCount> {
        let count = match self {
            SnapshotTreeEntry::Namespace(entry) => &entry.verify,
            SnapshotTreeEntry::Group(entry) => &entry.verify,
            SnapshotTreeEntry::Snapshot(..) | SnapshotTreeEntry::File(_) => return None,
        };
        (count.total() > 0).then_some(count)
    }
}

fn namespace_key(ns: &BackupNamespace) -> Key {
    Key::from(format!("ns:{ns}"))
}

fn group_key(ns: &BackupNamespace, group: &BackupGroup) -> Key {
    Key::from(format!("group:{ns}:{group}"))
}

impl ExtractPrimaryKey for SnapshotTreeEntry {
    fn extract_key(&self) -> Key {
        match self {
            SnapshotTreeEntry::Namespace(entry) => namespace_key(&entry.ns),
            SnapshotTreeEntry::Group(entry) => group_key(&entry.ns, &entry.group),
            SnapshotTreeEntry::Snapshot(ns, entry) => {
                Key::from(format!("snapshot:{ns}:{}", entry.backup))
            }
            SnapshotTreeEntry::File(entry) => Key::from(format!(
                "file:{}:{}:{}",
                entry.ns, entry.backup, entry.file.filename
            )),
        }
    }
}

/// The order of the tree: groups before the namespaces below them, as in Proxmox Backup Server.
fn compare_entries(a: &SnapshotTreeEntry, b: &SnapshotTreeEntry) -> Ordering {
    match (a, b) {
        (SnapshotTreeEntry::Group(a), SnapshotTreeEntry::Group(b)) => {
            locale_compare(a.group.to_string(), &b.group.to_string(), true)
        }
        (SnapshotTreeEntry::Snapshot(_, a), SnapshotTreeEntry::Snapshot(_, b)) => {
            a.backup.cmp(&b.backup)
        }
        (SnapshotTreeEntry::Namespace(a), SnapshotTreeEntry::Namespace(b)) => a.ns.cmp(&b.ns),
        (SnapshotTreeEntry::File(a), SnapshotTreeEntry::File(b)) => {
            a.file.filename.cmp(&b.file.filename)
        }
        (SnapshotTreeEntry::Group(_), SnapshotTreeEntry::Namespace(_)) => Ordering::Less,
        (SnapshotTreeEntry::Namespace(_), SnapshotTreeEntry::Group(_)) => Ordering::Greater,
        _ => Ordering::Equal,
    }
}

#[allow(clippy::large_enum_variant)]
enum Msg {
    SelectionChange,
    StoreChanged,
    ConsumeBuffer,
    UpdateBuffer(usize, Rc<BackupNamespace>, SnapshotListItem),
    Filter(String),
    ApplyFilter,
    NamespacesLoaded(usize, Result<Vec<NamespaceListItem>, Error>),
    Reload,
    LoadFinished(usize, Rc<BackupNamespace>, Result<(), Error>),
}

struct SnapshotListComp {
    store: TreeStore<SnapshotTreeEntry>,
    selection: Selection,
    _async_pool: AsyncPool,
    columns: Rc<Vec<DataTableHeader<SnapshotTreeEntry>>>,
    /// All namespaces in the tree, the root namespace first.
    namespaces: Vec<Rc<BackupNamespace>>,
    namespaces_loading: bool,
    namespace_error: Option<String>,
    /// The nodes expanded before the last reload, expanded again as they are loaded.
    expanded: HashSet<Key>,
    buffer: Vec<(Rc<BackupNamespace>, SnapshotListItem)>,
    /// The number of namespaces whose snapshots are being loaded.
    snapshot_loads: usize,
    interval: Option<Interval>,
    /// Counts the reloads, so that answers to the loads of an earlier one are ignored.
    generation: usize,
    filter: String,
    _filter_timeout: Option<Timeout>,
    /// The nodes that the filter expanded, as they were above a match, collapsed again when the
    /// filter is cleared.
    filter_expanded: HashSet<Key>,
}

impl SnapshotListComp {
    fn columns(store: TreeStore<SnapshotTreeEntry>) -> Rc<Vec<DataTableHeader<SnapshotTreeEntry>>> {
        Rc::new(vec![
            // fits a snapshot name one namespace deep, the comments get an equal share of the rest
            DataTableColumn::new(tr!("Backup Dir"))
                .width("minmax(330px, 1fr)")
                .tree_column(store.clone())
                .sorter(compare_entries)
                .render(render_name)
                .into(),
            DataTableColumn::new(tr!("Comment"))
                .width("minmax(140px, 1fr)")
                .sorter(|a: &SnapshotTreeEntry, b: &SnapshotTreeEntry| {
                    sort_key(a, a.comment()).cmp(&sort_key(b, b.comment()))
                })
                .render_cell(render_comment)
                .into(),
            DataTableColumn::new(tr!("Backup Time"))
                .width("160px")
                .sorter(|a: &SnapshotTreeEntry, b: &SnapshotTreeEntry| {
                    sort_key(a, a.time()).cmp(&sort_key(b, b.time()))
                })
                .render(|item: &SnapshotTreeEntry| match item.time() {
                    Some(time) => render_epoch(time).into(),
                    None => html! {},
                })
                .into(),
            DataTableColumn::new(tr!("Size"))
                .width("100px")
                .justify("right")
                .sorter(|a: &SnapshotTreeEntry, b: &SnapshotTreeEntry| {
                    sort_key(a, a.size()).cmp(&sort_key(b, b.size()))
                })
                .render(|item: &SnapshotTreeEntry| match item.size() {
                    Some(size) => HumanByte::from(size).to_string().into(),
                    None => html! {},
                })
                .into(),
            DataTableColumn::new(tr!("Count"))
                .width("75px")
                .justify("right")
                .sorter(|a: &SnapshotTreeEntry, b: &SnapshotTreeEntry| {
                    sort_key(a, snapshot_count(a)).cmp(&sort_key(b, snapshot_count(b)))
                })
                .render(|item: &SnapshotTreeEntry| match snapshot_count(item) {
                    Some(count) => count.into(),
                    None => html! {},
                })
                .into(),
            DataTableColumn::new(tr!("Owner"))
                .width("minmax(100px, 200px)")
                .hidden(true)
                .render(|item: &SnapshotTreeEntry| item.owner().unwrap_or_default().into())
                .into(),
            DataTableColumn::new(tr!("Encrypted"))
                .width("130px")
                .render(render_encryption)
                .into(),
            DataTableColumn::new(tr!("Verify State"))
                .width("130px")
                .sorter(compare_verification)
                .render(render_verification)
                .into(),
        ])
    }

    fn loading(&self) -> bool {
        self.namespaces_loading || self.snapshot_loads > 0
    }

    fn reload(&mut self, ctx: &PwtContext<Self>) {
        if let Some(root) = self.store.read().root() {
            self.expanded = root.extract_expanded_state();
        }
        // dropping the pool aborts the running loads
        self._async_pool = AsyncPool::new();
        self.generation += 1;
        self.buffer.clear();
        self.snapshot_loads = 0;
        self.interval = None;
        self.namespace_error = None;

        let root = Rc::new(BackupNamespace::root());
        self.namespaces = vec![root.clone()];
        {
            let mut store = self.store.write();
            let mut node = store.set_root(SnapshotTreeEntry::Namespace(NamespaceEntry {
                ns: root.clone(),
                name: String::new(),
                state: LoadState::NotLoaded,
                verify: Default::default(),
            }));
            node.set_leaf_node(false);
            node.set_expanded(self.expanded.contains(&namespace_key(&root)));
        }

        let props = ctx.props();
        let url = format!(
            "/pbs/remotes/{}/datastore/{}/namespaces",
            percent_encode_component(&props.remote),
            percent_encode_component(&props.datastore),
        );
        self.namespaces_loading = true;
        let generation = self.generation;
        self._async_pool
            .send_future(ctx.link().clone(), async move {
                Msg::NamespacesLoaded(generation, proxmox_yew_comp::http_get(url, None).await)
            });

        self.load_expanded(ctx);
        self.refilter();
    }

    /// The filter in lower case, if it is long enough to apply.
    fn filter_text(&self) -> Option<String> {
        (self.filter.chars().count() >= FILTER_MIN_LENGTH).then(|| self.filter.to_lowercase())
    }

    fn apply_filter(&mut self) {
        let Some(text) = self.filter_text() else {
            self.store.set_filter(None);
            // what the user expanded meanwhile stays expanded
            let mut store = self.store.write();
            for key in self.filter_expanded.drain() {
                if let Some(mut node) = store.lookup_node_mut(&key) {
                    node.set_expanded(false);
                }
            }
            return;
        };
        let mut shown = HashSet::new();
        if let Some(mut root) = self.store.write().root_mut() {
            show_matches(
                &mut root,
                &text,
                false,
                &mut shown,
                &mut self.filter_expanded,
            );
        }
        self.store
            .set_filter(move |entry: &SnapshotTreeEntry| shown.contains(&entry.extract_key()));
    }

    /// Applies the filter to what changed in the tree.
    fn refilter(&mut self) {
        if self.filter_text().is_some() {
            self.apply_filter();
        }
    }

    /// Whether a namespace was not expanded yet, so that the filter cannot search it.
    fn has_unopened_namespace(&self) -> bool {
        let store = self.store.read();
        self.namespaces.iter().any(|ns| {
            store.lookup_node(&namespace_key(ns)).is_some_and(|node| {
                matches!(
                    node.record(),
                    SnapshotTreeEntry::Namespace(NamespaceEntry {
                        state: LoadState::NotLoaded,
                        ..
                    })
                )
            })
        })
    }

    /// Starts to load the snapshots of the namespaces that are not loaded yet and shown expanded,
    /// so expanded with all namespaces above them. Returns whether it started any.
    fn load_expanded(&mut self, ctx: &PwtContext<Self>) -> bool {
        let mut pending = Vec::new();
        let mut store = self.store.write();
        for ns in &self.namespaces {
            let key = namespace_key(ns);
            let Some(node) = store.lookup_node(&key) else {
                continue;
            };
            let SnapshotTreeEntry::Namespace(entry) = node.record() else {
                continue;
            };
            let state = match &entry.state {
                LoadState::NotLoaded
                | LoadState::Failed {
                    collapsed: true, ..
                } if is_open(&node) => {
                    pending.push(ns.clone());
                    LoadState::Loading
                }
                LoadState::Failed {
                    error,
                    collapsed: false,
                } if !node.expanded() => LoadState::Failed {
                    error: error.clone(),
                    collapsed: true,
                },
                _ => continue,
            };
            if let Some(mut node) = store.lookup_node_mut(&key) {
                if let SnapshotTreeEntry::Namespace(entry) = node.record_mut() {
                    entry.state = state;
                }
            }
        }
        drop(store);

        for ns in pending.iter() {
            self.load_snapshots(ctx, ns.clone());
        }
        !pending.is_empty()
    }

    fn load_snapshots(&mut self, ctx: &PwtContext<Self>, ns: Rc<BackupNamespace>) {
        let props = ctx.props();
        let remote = props.remote.clone();
        let datastore = props.datastore.clone();
        let link = ctx.link().clone();
        let generation = self.generation;
        self._async_pool
            .send_future(ctx.link().clone(), async move {
                let callback = link.callback({
                    let ns = ns.clone();
                    move |item| Msg::UpdateBuffer(generation, ns.clone(), item)
                });
                let res = list_snapshots(remote, datastore, (*ns).clone(), callback).await;
                link.send_message(Msg::ConsumeBuffer);
                Msg::LoadFinished(generation, ns, res)
            });
        self.snapshot_loads += 1;
        if self.interval.is_none() {
            self.interval = Some(Interval::new(250, {
                let link = ctx.link().clone();
                move || link.send_message(Msg::ConsumeBuffer)
            }));
        }
    }

    /// Adds the namespaces below the root namespace to the tree, each below the nearest namespace
    /// above it in the list, as the remote lists only the namespaces that we may see.
    fn add_namespaces(&mut self, mut list: Vec<NamespaceListItem>) {
        // parents sort before their children
        list.sort_by(|a, b| a.ns.cmp(&b.ns));
        let mut store = self.store.write();
        for item in list {
            if item.ns.is_root() {
                continue;
            }
            let mut parent = item.ns.parent();
            while !parent.is_root() && store.lookup_node(&namespace_key(&parent)).is_none() {
                parent = parent.parent();
            }
            let Some(mut parent_node) = store.lookup_node_mut(&namespace_key(&parent)) else {
                continue;
            };
            let name = item
                .ns
                .components()
                .skip(parent.depth())
                .collect::<Vec<_>>()
                .join("/");
            let ns = Rc::new(item.ns);
            let mut node = parent_node.append(SnapshotTreeEntry::Namespace(NamespaceEntry {
                ns: ns.clone(),
                name,
                state: LoadState::NotLoaded,
                verify: Default::default(),
            }));
            node.set_leaf_node(false);
            node.set_expanded(self.expanded.contains(&namespace_key(&ns)));
            self.namespaces.push(ns);
        }
        store.sort_by(true, compare_entries);
    }

    fn consume_buffer(&mut self) -> bool {
        let data = std::mem::take(&mut self.buffer);
        if data.is_empty() {
            return false;
        }
        let now = (Date::now() / 1000.0) as i64;
        let mut store = self.store.write();
        let mut changed_nodes = HashSet::new();

        for (ns, item) in data {
            let ns_key = namespace_key(&ns);
            let group_key = group_key(&ns, &item.backup.group);
            if store.lookup_node(&group_key).is_none() {
                let Some(mut ns_node) = store.lookup_node_mut(&ns_key) else {
                    continue;
                };
                changed_nodes.insert(ns_key.clone());
                let mut group = ns_node.append(SnapshotTreeEntry::Group(GroupEntry {
                    ns: ns.clone(),
                    group: item.backup.group.clone(),
                    verify: Default::default(),
                    encryption: Default::default(),
                    latest: None,
                }));
                group.set_expanded(self.expanded.contains(&group_key));
            }
            if let Some(mut ns_node) = store.lookup_node_mut(&ns_key) {
                if let SnapshotTreeEntry::Namespace(entry) = ns_node.record_mut() {
                    entry.verify.add(item.verification.as_ref(), now);
                }
            }
            let Some(mut group) = store.lookup_node_mut(&group_key) else {
                continue;
            };
            if let SnapshotTreeEntry::Group(entry) = group.record_mut() {
                entry.add(&item, now);
            }
            let mut files = item.files.clone();
            files.sort_by(|a, b| a.filename.cmp(&b.filename));
            let backup = item.backup.clone();
            let fingerprint = item.fingerprint.clone();
            let mut snapshot = group.append(SnapshotTreeEntry::Snapshot(ns.clone(), item));
            snapshot.set_expanded(self.expanded.contains(&snapshot.key()));
            for file in files {
                snapshot.append(SnapshotTreeEntry::File(FileEntry {
                    ns: ns.clone(),
                    backup: backup.clone(),
                    fingerprint: fingerprint.clone(),
                    file,
                }));
            }
            changed_nodes.insert(group_key);
        }

        for key in changed_nodes {
            if let Some(mut node) = store.lookup_node_mut(&key) {
                node.sort_by(false, compare_entries);
            }
        }
        true
    }

    fn finish_load(&mut self, ns: &BackupNamespace, res: Result<(), Error>) {
        self.snapshot_loads = self.snapshot_loads.saturating_sub(1);
        if self.snapshot_loads == 0 {
            self.interval = None;
        }
        let mut store = self.store.write();
        let Some(mut node) = store.lookup_node_mut(&namespace_key(ns)) else {
            return;
        };
        let state = match res {
            // nothing to expand, the caret would only suggest there is
            Ok(()) if node.children_count() == 0 => {
                node.set_leaf_node(true);
                LoadState::Loaded
            }
            Ok(()) => LoadState::Loaded,
            Err(err) => {
                // what arrived before the error is incomplete and would be listed twice by a retry
                for pos in (0..node.children_count()).rev() {
                    if node
                        .child(pos)
                        .is_some_and(|child| matches!(child.record(), SnapshotTreeEntry::Group(_)))
                    {
                        node.remove_child_tree(pos);
                    }
                }
                if node.children_count() == 0 {
                    node.set_expanded(false);
                }
                LoadState::Failed {
                    error: crate::error_text(&err),
                    collapsed: false,
                }
            }
        };
        if let SnapshotTreeEntry::Namespace(entry) = node.record_mut() {
            if matches!(state, LoadState::Failed { .. }) {
                // the groups it counted are gone
                entry.verify = SnapshotVerifyCount::default();
            }
            entry.state = state;
        }
    }
}

impl Component for SnapshotListComp {
    type Message = Msg;
    type Properties = SnapshotList;

    fn create(ctx: &PwtContext<Self>) -> Self {
        let store = TreeStore::new()
            .view_root(true)
            .on_change(ctx.link().callback(|_| Msg::StoreChanged));

        let selection = Selection::new().on_select(ctx.link().callback(|_| Msg::SelectionChange));

        let mut this = Self {
            columns: Self::columns(store.clone()),
            store,
            selection,
            _async_pool: AsyncPool::new(),
            namespaces: Vec::new(),
            namespaces_loading: false,
            namespace_error: None,
            expanded: HashSet::from([namespace_key(&BackupNamespace::root())]),
            buffer: Vec::new(),
            snapshot_loads: 0,
            interval: None,
            generation: 0,
            filter: String::new(),
            _filter_timeout: None,
            filter_expanded: HashSet::new(),
        };
        this.reload(ctx);
        this
    }

    fn changed(&mut self, ctx: &PwtContext<Self>, old_props: &Self::Properties) -> bool {
        if ctx.props() != old_props {
            // the expanded nodes of another datastore do not apply
            self.store.clear();
            self.expanded = HashSet::from([namespace_key(&BackupNamespace::root())]);
            self.filter_expanded.clear();
            self.reload(ctx);
        }
        true
    }

    fn update(&mut self, ctx: &PwtContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::SelectionChange => true,
            // a namespace may have been expanded
            Msg::StoreChanged => self.load_expanded(ctx),
            Msg::ConsumeBuffer => {
                let changed = self.consume_buffer();
                if changed {
                    self.refilter();
                }
                changed
            }
            Msg::UpdateBuffer(generation, ..)
            | Msg::NamespacesLoaded(generation, _)
            | Msg::LoadFinished(generation, ..)
                if generation != self.generation =>
            {
                false
            }
            Msg::UpdateBuffer(_, ns, item) => {
                self.buffer.push((ns, item));
                false
            }
            Msg::Filter(filter) => {
                self.filter = filter;
                if self.filter.is_empty() {
                    self._filter_timeout = None;
                    self.apply_filter();
                } else {
                    let link = ctx.link().clone();
                    self._filter_timeout = Some(Timeout::new(FILTER_DELAY_MS, move || {
                        link.send_message(Msg::ApplyFilter)
                    }));
                }
                true
            }
            Msg::ApplyFilter => {
                self._filter_timeout = None;
                self.apply_filter();
                true
            }
            Msg::NamespacesLoaded(_, res) => {
                self.namespaces_loading = false;
                match res {
                    Ok(list) => {
                        self.add_namespaces(list);
                        self.refilter();
                    }
                    Err(err) => {
                        self.namespace_error = Some(tr!(
                            "Could not load the namespaces: {0}",
                            crate::error_text(&err)
                        ))
                    }
                }
                self.load_expanded(ctx);
                true
            }
            Msg::Reload => {
                self.reload(ctx);
                true
            }
            Msg::LoadFinished(_, ns, res) => {
                self.finish_load(&ns, res);
                self.refilter();
                true
            }
        }
    }

    fn view(&self, ctx: &PwtContext<Self>) -> Html {
        let link = ctx.link();
        let loading = self.loading();
        let mut filter = Field::new()
            .value(self.filter.clone())
            .aria_label(tr!("Filter content"))
            .placeholder(tr!("Filter"))
            .on_input(link.callback(Msg::Filter));
        if !self.filter.is_empty() {
            filter.add_trigger(
                Trigger::new("fa fa-times")
                    .tip(tr!("Clear filter"))
                    .attribute("aria-label", AttrValue::from(tr!("Clear filter")))
                    .on_activate(link.callback(|_| Msg::Filter(String::new()))),
                true,
            );
        }
        // says why namespaces that were not expanded show without a match
        let unsearched =
            (self.filter_text().is_some() && self.has_unopened_namespace()).then(|| {
                Row::new()
                    .padding(2)
                    .gap(2)
                    .class(AlignItems::Center)
                    .with_child(Fa::new("info-circle"))
                    .with_child(tr!(
                        "The filter searches only namespaces that were expanded. Expand a namespace to search it as well."
                    ))
            });

        Column::new()
            .class(css::FlexFit)
            .with_optional_child(
                loading.then_some(
                    Container::new().style("position", "relative").with_child(
                        Progress::new()
                            .style("position", "absolute")
                            .style("left", "0")
                            .style("right", "0"),
                    ),
                ),
            )
            .with_child(
                Toolbar::new()
                    .border_bottom(true)
                    .with_child(filter)
                    .with_flex_spacer()
                    .with_child(
                        pwt::widget::Button::refresh(loading)
                            .on_activate(link.callback(|_| Msg::Reload)),
                    ),
            )
            .with_optional_child(unsearched)
            .with_child(
                DataTable::new(self.columns.clone(), self.store.clone())
                    .class(css::FlexFit)
                    .selection(self.selection.clone()),
            )
            .with_optional_child(self.namespace_error.as_deref().map(error_message))
            .into()
    }
}

async fn list_snapshots(
    remote: String,
    datastore: String,
    namespace: BackupNamespace,
    callback: yew::Callback<SnapshotListItem>,
) -> Result<(), Error> {
    let mut path = format!(
        "/api2/json/pbs/remotes/{}/datastore/{}/snapshots",
        percent_encode_component(&remote),
        percent_encode_component(&datastore),
    );
    if !namespace.is_root() {
        path.push_str(&format!(
            "?ns={}",
            percent_encode_component(&namespace.to_string())
        ));
    }

    // TODO: refactor application/json-seq helper for general purpose use
    let abort = pwt::WebSysAbortGuard::new()?;
    let response = gloo_net::http::Request::get(&path)
        .header("cache-control", "no-cache")
        .header("accept", "application/json-seq")
        .abort_signal(Some(&abort.signal()))
        .send()
        .await?;

    if !response.ok() {
        // the API returns the error as plain text body
        let mut message = response.text().await.unwrap_or_default();
        if message.is_empty() {
            message = response.status_text();
        }
        bail!(tr!("Could not load the snapshot list: {0}", message));
    }

    let raw_reader = response
        .body()
        .ok_or_else(|| format_err!(tr!("response contained no body")))?;

    let mut stream = Stream::try_from(raw_reader)?;

    while let Some(entry) = stream.next::<pbs_api_types::SnapshotListItem>().await? {
        callback.emit(entry);
    }

    Ok(())
}

fn render_name(item: &SnapshotTreeEntry) -> Html {
    let (icon, name) = match item {
        SnapshotTreeEntry::Namespace(entry) => {
            let (icon, name) = if entry.ns.is_root() {
                ("database", tr!("Root Namespace"))
            } else {
                ("object-group", entry.name.clone())
            };
            match &entry.state {
                LoadState::Loading => {
                    let icon = Container::from_tag("i").class("pwt-loading-icon");
                    return render_tree_column(icon.into(), name.clone())
                        .attribute("title", name)
                        .into();
                }
                // as the resource tree shows a remote that failed to load
                LoadState::Failed { error: err, .. } => {
                    let icon = Container::new()
                        .class("pdm-type-icon")
                        .with_child(Fa::new(icon).fixed_width())
                        .with_child(Fa::from(Status::Error).fixed_width().class("status-icon"));
                    let row = render_tree_column(icon.into(), format!("{name} - {err}"));
                    return Tooltip::new(row)
                        .style("min-width", "0")
                        .tip(err.clone())
                        .into();
                }
                LoadState::NotLoaded | LoadState::Loaded => (icon, name),
            }
        }
        SnapshotTreeEntry::Group(entry) => (
            match entry.group.ty {
                BackupType::Vm => "desktop",
                BackupType::Ct => "cube",
                BackupType::Host => "building",
                BackupType::UnknownEnumValue(_) => "question-circle-o",
            },
            entry.group.to_string(),
        ),
        SnapshotTreeEntry::Snapshot(_, entry) => ("folder-o", entry.backup.to_string()),
        SnapshotTreeEntry::File(entry) => ("file-o", entry.file.filename.clone()),
    };
    let protected = matches!(item, SnapshotTreeEntry::Snapshot(_, entry) if entry.protected);
    // the title shows a name cut by a narrow column
    let title = match protected {
        true => tr!("{0} (protected)", name),
        false => name.clone(),
    };
    // the shield of Proxmox Backup Server, after the name so that a cut name does not hide it
    let shield = protected.then(|| {
        Fa::new("shield")
            .fixed_width()
            .class(FontColor::Success)
            .style("flex-shrink", "0")
    });
    render_tree_column(Fa::new(icon).fixed_width().into(), name)
        .attribute("title", title)
        .with_optional_child(shield)
        .into()
}

/// Whether the node and all nodes above it are expanded, so that its children are shown.
fn is_open(node: &KeyedSlabTreeNodeRef<SnapshotTreeEntry>) -> bool {
    node.expanded() && node.parent().is_none_or(|parent| is_open(&parent))
}

fn render_comment(args: &mut DataTableCellRenderArgs<SnapshotTreeEntry>) -> Html {
    let item = args.record();
    let Some(comment) = item.comment() else {
        return html! {};
    };
    let text = Container::new()
        .class(TextTruncate)
        .attribute("title", comment.to_string())
        .with_child(comment);
    match item {
        // like Proxmox Backup Server, a collapsed group shows the comment of its newest snapshot
        SnapshotTreeEntry::Group(_) if args.is_expanded() => html! {},
        SnapshotTreeEntry::Group(_) => text.class(Opacity::ThreeQuarters).into(),
        _ => text.into(),
    }
}

fn snapshot_count(item: &SnapshotTreeEntry) -> Option<u32> {
    match item {
        SnapshotTreeEntry::Group(entry) => Some(entry.verify.total()),
        _ => None,
    }
}

fn render_encryption(item: &SnapshotTreeEntry) -> Html {
    let Some(encryption) = item.encryption() else {
        return html! {};
    };
    let (icon, text) = match encryption {
        Encryption::None => (None, tr!("No")),
        Encryption::Mixed => (None, tr!("Mixed")),
        Encryption::Signed => (Some(Fa::new("lock").class(Opacity::Half)), tr!("Signed")),
        Encryption::Encrypted => (
            Some(Fa::new("lock").class(FontColor::Success)),
            tr!("Encrypted"),
        ),
    };
    let icon: Option<Html> = icon.map(|icon| icon.fixed_width().padding_end(2).into());
    let content = html! {<>{icon}<span>{text}</span></>};
    // a group may have snapshots with different keys
    let key = match item {
        _ if encryption == Encryption::None => None,
        SnapshotTreeEntry::Snapshot(_, snapshot) => snapshot.fingerprint.as_ref(),
        SnapshotTreeEntry::File(entry) => entry.fingerprint.as_ref(),
        _ => None,
    };
    match key {
        Some(key) => Tooltip::new(content).tip(tr!("Key: {0}", key)).into(),
        None => content,
    }
}

/// The key to sort a column by `value`, which keeps the namespaces after the groups next to them.
fn sort_key<T: Ord>(item: &SnapshotTreeEntry, value: T) -> (bool, T) {
    (matches!(item, SnapshotTreeEntry::Namespace(_)), value)
}

/// Sorts the groups and namespaces with failed, not verified and outdated snapshots first, as
/// Proxmox Backup Server does, and namespaces without a state of their own last.
fn compare_verification(a: &SnapshotTreeEntry, b: &SnapshotTreeEntry) -> Ordering {
    let key = |item: &SnapshotTreeEntry| {
        let state = item
            .verify_count()
            .map(|count| Reverse((count.failed, count.none, count.outdated, count.ok)));
        sort_key(item, (state.is_none(), state))
    };
    key(a).cmp(&key(b))
}

/// Collects the keys of the nodes to show for the filter `text`, in lower case: those that match,
/// those below a match, namespaces that it cannot search as they failed to load or were not
/// expanded yet, and those above any of them. It expands those above unless they are namespaces
/// not expanded yet, as the filter does not load anything, and adds those it expanded to
/// `expanded`. Returns whether `node` is shown.
fn show_matches(
    node: &mut KeyedSlabTreeNodeMut<SnapshotTreeEntry>,
    text: &str,
    below_match: bool,
    shown: &mut HashSet<Key>,
    expanded: &mut HashSet<Key>,
) -> bool {
    let matches = below_match || node.record().matches(text);
    let opened = match node.record() {
        SnapshotTreeEntry::Namespace(entry) => {
            matches!(entry.state, LoadState::Loading | LoadState::Loaded)
        }
        _ => true,
    };
    let unsearched = matches!(node.record(), SnapshotTreeEntry::Namespace(_)) && !opened;
    let mut above_match = false;
    for pos in 0..node.children_count() {
        if let Some(mut child) = node.child_mut(pos) {
            above_match |= show_matches(&mut child, text, matches, shown, expanded);
        }
    }
    if above_match && !matches && opened && !node.expanded() {
        node.set_expanded(true);
        expanded.insert(node.key());
    }
    let show = matches || above_match || unsearched;
    if show {
        shown.insert(node.key());
    }
    show
}

/// Whether a verification started at `starttime` is over 30 days old at `now`, both in seconds.
fn verification_outdated(starttime: i64, now: i64) -> bool {
    now - starttime > 30 * 24 * 60 * 60
}

/// Renders the verification state summed up over several snapshots, with the texts and icons of
/// Proxmox Backup Server. The tooltip of a namespace says that it counts only the snapshots
/// directly in it, as the namespaces below have their own rows.
fn render_verify_counts(counts: &SnapshotVerifyCount, namespace: bool) -> Html {
    let SnapshotVerifyCount {
        ok,
        failed,
        none,
        outdated,
    } = *counts;
    let (icon, text, tip) = if failed > 0 {
        let text = if ok == 0 && none == 0 {
            tr!("All failed")
        } else {
            tr!("{0} failed", failed)
        };
        let tip = tr!("{0} OK, {1} failed, {2} not verified yet", ok, failed, none);
        (Fa::new("times").class(FontColor::Error), text, tip)
    } else if none == 0 && outdated > 0 {
        (
            Fa::new("check").class(FontColor::Warning),
            tr!("All OK (old)"),
            tr!("All OK, but some snapshots were not verified in last 30 days"),
        )
    } else if none == 0 {
        (
            Fa::new("check").class(FontColor::Success),
            tr!("All OK"),
            tr!("All snapshots verified at least once in last 30 days"),
        )
    } else if ok == 0 {
        (
            Fa::new("question-circle-o").class(FontColor::Warning),
            tr!("None"),
            tr!("{0} not verified yet", none),
        )
    } else {
        (
            Fa::new("check").class(Opacity::Half),
            tr!("{0} OK", ok),
            tr!("{0} OK, {1} not verified yet", ok, none),
        )
    };
    let icon = icon.fixed_width().padding_end(2);
    let content = Tooltip::new(html! {<>{icon}<span>{text}</span></>});
    match namespace {
        true => content
            .rich_tip(lines([tr!("Snapshots directly in this namespace:"), tip]))
            .into(),
        false => content.tip(tip).into(),
    }
}

fn render_verification(entry: &SnapshotTreeEntry) -> Html {
    let now = (Date::now() / 1000.0) as i64;
    match entry {
        // without snapshots of its own, there is nothing to sum up, not "All OK"
        SnapshotTreeEntry::Namespace(entry) if entry.verify.total() > 0 => {
            render_verify_counts(&entry.verify, true)
        }
        SnapshotTreeEntry::Namespace(_) | SnapshotTreeEntry::File(_) => "".into(),
        SnapshotTreeEntry::Group(entry) => render_verify_counts(&entry.verify, false),
        SnapshotTreeEntry::Snapshot(_, entry) => match &entry.verification {
            Some(state) => {
                let outdated = verification_outdated(state.upid.starttime, now);
                let (text, icon_class, class) = match state.state {
                    VerifyState::Ok if outdated => (tr!("OK"), "check", FontColor::Warning),
                    VerifyState::Ok => (tr!("OK"), "check", FontColor::Success),
                    VerifyState::Failed => (tr!("Failed"), "times", FontColor::Error),
                    VerifyState::UnknownEnumValue(s) => (
                        tr!("Unknown ({0})", s),
                        "question-circle-o",
                        FontColor::Error,
                    ),
                };
                let icon = Fa::new(icon_class)
                    .class(class)
                    .fixed_width()
                    .padding_end(2);
                let started = render_epoch(state.upid.starttime);
                Tooltip::new(html! {<>{icon}<span>{text}</span></>})
                    .tip(if outdated {
                        tr!("Last verify task over 30 days ago: {0}", started)
                    } else {
                        tr!("Last verify task started on {0}", started)
                    })
                    .into()
            }
            None => {
                let icon = Fa::new("question-circle-o")
                    .class(FontColor::Warning)
                    .fixed_width()
                    .padding_end(2);
                let text = tr!("None");
                html! {<>{icon}{text}</>}
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use pbs_api_types::{SnapshotListItem, SnapshotVerifyState};

    use super::{
        Encryption, EncryptionCount, SnapshotVerifyCount, snapshot_encryption,
        verification_outdated,
    };

    const DAY: i64 = 24 * 60 * 60;

    #[test]
    fn verification_is_outdated_after_30_days() {
        let now = 1_800_000_000;
        assert!(!verification_outdated(now - 30 * DAY, now));
        assert!(verification_outdated(now - 30 * DAY - 1, now));
        assert!(verification_outdated(now - 31 * DAY, now));
    }

    #[test]
    fn verify_counts_take_unknown_states_as_failed() {
        let now = 1_800_000_000;
        let state = |state: &str, starttime: i64| -> SnapshotVerifyState {
            serde_json::from_value(serde_json::json!({
                "upid": format!(
                    "UPID:pbs:00000001:00000001:00000001:{starttime:08X}:verify:store:root@pam:"
                ),
                "state": state,
            }))
            .unwrap()
        };
        let mut counts = SnapshotVerifyCount::default();
        counts.add(Some(&state("ok", now)), now);
        counts.add(Some(&state("ok", now - 31 * DAY)), now);
        counts.add(Some(&state("failed", now)), now);
        counts.add(Some(&state("unknown-to-us", now)), now);
        counts.add(None, now);
        let expected = SnapshotVerifyCount {
            ok: 2,
            failed: 2,
            none: 1,
            outdated: 1,
        };
        assert_eq!(counts, expected);
        assert_eq!(counts.total(), 5);
    }

    #[test]
    fn encryption_is_summed_up_as_in_pbs() {
        let snapshot = |modes: &[&str]| -> SnapshotListItem {
            let mut files = vec![serde_json::json!({
                "filename": "index.json.blob",
                "crypt-mode": "none",
            })];
            for (n, mode) in modes.iter().enumerate() {
                files.push(serde_json::json!({
                    "filename": format!("drive-scsi{n}.img.fidx"),
                    "crypt-mode": mode,
                }));
            }
            serde_json::from_value(serde_json::json!({
                "backup-type": "vm",
                "backup-id": "100",
                "backup-time": 1_800_000_000,
                "files": files,
            }))
            .unwrap()
        };
        // the index does not count
        assert_eq!(
            snapshot_encryption(&snapshot(&["encrypt"])),
            Encryption::Encrypted
        );
        assert_eq!(
            snapshot_encryption(&snapshot(&["sign-only"])),
            Encryption::Signed
        );
        assert_eq!(
            snapshot_encryption(&snapshot(&["encrypt", "none"])),
            Encryption::Mixed
        );
        assert_eq!(
            snapshot_encryption(&snapshot(&["encrypt", "sign-only"])),
            Encryption::Mixed
        );
        assert_eq!(snapshot_encryption(&snapshot(&[])), Encryption::None);

        let mut group = EncryptionCount::default();
        group.add(Encryption::Encrypted);
        assert_eq!(group.encryption(), Encryption::Encrypted);
        group.add(Encryption::None);
        assert_eq!(group.encryption(), Encryption::Mixed);
    }
}
