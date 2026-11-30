//! Streaming snapshot listing.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::rc::Rc;

use anyhow::{Error, bail, format_err};
use gloo_timers::callback::Interval;
use js_sys::Date;
use proxmox_yew_comp::Status;
use proxmox_yew_comp::utils::render_epoch;
use pwt::css::{FontColor, Opacity};
use yew::virtual_dom::{Key, VComp, VNode};
use yew::{Properties, html};

use pwt::prelude::Context as PwtContext;
use pwt::prelude::{Component, Html, tr};
use pwt::props::{
    ContainerBuilder, CssBorderBuilder, CssPaddingBuilder, ExtractPrimaryKey, WidgetBuilder,
    WidgetStyleBuilder,
};
use pwt::state::{KeyedSlabTreeNodeRef, Selection, TreeStore};
use pwt::widget::data_table::{DataTable, DataTableColumn, DataTableHeader};
use pwt::widget::{Column, Container, Fa, Progress, Toolbar, Tooltip, error_message};
use pwt::{AsyncPool, css};

use pbs_api_types::percent_encoding::percent_encode_component;
use pbs_api_types::{
    BackupGroup, BackupNamespace, BackupType, NamespaceListItem, SnapshotListItem,
    SnapshotVerifyState, VerifyState,
};

use proxmox_yew_comp::http_stream::Stream;

use crate::locale_compare;
use crate::renderer::{lines, render_tree_column};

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

#[derive(PartialEq, Clone)]
struct GroupEntry {
    ns: Rc<BackupNamespace>,
    group: BackupGroup,
    verify: SnapshotVerifyCount,
}

#[derive(PartialEq, Clone)]
enum SnapshotTreeEntry {
    Namespace(NamespaceEntry),
    Group(GroupEntry),
    Snapshot(Rc<BackupNamespace>, SnapshotListItem),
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
}

impl SnapshotListComp {
    fn columns(store: TreeStore<SnapshotTreeEntry>) -> Rc<Vec<DataTableHeader<SnapshotTreeEntry>>> {
        Rc::new(vec![
            DataTableColumn::new(tr!("Backup Dir"))
                .flex(1)
                .tree_column(store.clone())
                .render(render_name)
                .into(),
            DataTableColumn::new(tr!("Count"))
                .justify("right")
                .render(|item: &SnapshotTreeEntry| match item {
                    SnapshotTreeEntry::Group(entry) => entry.verify.total().into(),
                    _ => "".into(),
                })
                .into(),
            DataTableColumn::new(tr!("Verify State"))
                .width("150px")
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
                entry.verify.add(item.verification.as_ref(), now);
            }
            group.append(SnapshotTreeEntry::Snapshot(ns, item));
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
        };
        this.reload(ctx);
        this
    }

    fn changed(&mut self, ctx: &PwtContext<Self>, old_props: &Self::Properties) -> bool {
        if ctx.props() != old_props {
            // the expanded nodes of another datastore do not apply
            self.store.clear();
            self.expanded = HashSet::from([namespace_key(&BackupNamespace::root())]);
            self.reload(ctx);
        }
        true
    }

    fn update(&mut self, ctx: &PwtContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::SelectionChange => true,
            // a namespace may have been expanded
            Msg::StoreChanged => self.load_expanded(ctx),
            Msg::ConsumeBuffer => self.consume_buffer(),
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
            Msg::NamespacesLoaded(_, res) => {
                self.namespaces_loading = false;
                match res {
                    Ok(list) => self.add_namespaces(list),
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
                true
            }
        }
    }

    fn view(&self, ctx: &PwtContext<Self>) -> Html {
        let link = ctx.link();
        let loading = self.loading();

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
                    .with_flex_spacer()
                    .with_child(
                        pwt::widget::Button::refresh(loading)
                            .on_activate(link.callback(|_| Msg::Reload)),
                    ),
            )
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
        SnapshotTreeEntry::Snapshot(_, entry) => ("file-o", entry.backup.to_string()),
    };
    // the title shows a name cut by a narrow column
    render_tree_column(Fa::new(icon).fixed_width().into(), name.clone())
        .attribute("title", name)
        .into()
}

/// Whether the node and all nodes above it are expanded, so that its children are shown.
fn is_open(node: &KeyedSlabTreeNodeRef<SnapshotTreeEntry>) -> bool {
    node.expanded() && node.parent().is_none_or(|parent| is_open(&parent))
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
        SnapshotTreeEntry::Namespace(_) => "".into(),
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
    use pbs_api_types::SnapshotVerifyState;

    use super::{SnapshotVerifyCount, verification_outdated};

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
}
