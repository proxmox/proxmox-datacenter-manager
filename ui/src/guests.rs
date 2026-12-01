//! Central, cross-remote list of all guests (QEMU VMs and LXC containers).
//!
//! Provides a single filterable view over the guests of every remote PDM
//! manages, reusing the cached `/resources/list` aggregation. It can be shown as
//! a flat sortable table or as a tree grouped by remote, and offers the common
//! life-cycle actions (start, shutdown, migrate), snapshot management, plus a
//! deep link into the originating remote's web UI. It is surfaced as a
//! top-level entry in the main menu.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use anyhow::Error;
use gloo_utils::window;
use serde::{Deserialize, Serialize};
use yew::virtual_dom::{Key, VComp, VNode};

use proxmox_human_byte::HumanByte;
use proxmox_yew_comp::utils::format_duration_human;
use proxmox_yew_comp::{
    AclContext, BulkGuestAction, LoadableComponent, LoadableComponentContext,
    LoadableComponentMaster, LoadableComponentScope, LoadableComponentScopeExt,
    LoadableComponentState, rrd_value_renderer,
};

use pwt::css::{AlignItems, ColorScheme, FlexFit, JustifyContent};
use pwt::prelude::*;
use pwt::props::{
    ContainerBuilder, CssPaddingBuilder, ExtractPrimaryKey, StorageLocation, WidgetBuilder,
    WidgetStyleBuilder,
};
use pwt::state::{KeyedSlabTree, PersistentState, Selection, Store, TreeStore};
use pwt::widget::data_table::{
    DataTable, DataTableCellRenderArgs, DataTableColumn, DataTableHeader, DataTableMouseEvent,
};
use pwt::widget::form::Field;
use pwt::widget::menu::MenuButton;
use pwt::widget::{Button, Column, Container, Fa, Row, SegmentedButton, Toolbar, Tooltip, Trigger};

use pdm_api_types::remotes::RemoteType;
use pdm_api_types::resource::{AsResourceView, RemoteResources, Resource};
use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY, RemoteUpid};
use pdm_search::SearchTerm;

use crate::pve::utils::{
    TagCount, guest_status_label, open_guest_console, render_guest_lock, render_guest_tags_limited,
    resource_matches_filter,
};
use crate::pve::{
    ConfirmGuestAction, GuestInfo, GuestRowActions, GuestType, PowerAction, PowerActionExt,
    blocked_reason,
};
use crate::renderer::{
    empty_state, remote_icon, render_resource_name, render_status_icon, render_tree_column,
};
use crate::{
    get_deep_url, navigate_to,
    widget::{BulkActionWindow, MigrateWindow, SnapshotWindow, bulk_action_disabled_reason},
};

/// Auto-reload interval for the cross-remote resource list.
const RELOAD_INTERVAL_MS: u32 = 10_000;

/// The number of tags a row shows, the others are counted.
const LIST_TAGS: usize = 2;
/// The width at which the tag of a row is cut, about eight characters.
const LIST_TAG_MAX_WIDTH: &str = "calc(8ch + 2 * var(--pwt-spacer-2))";

/// The width of the tags column, keeping at least room for one tag at its maximum width, the
/// count of the others (up to three characters), the gap between them and the padding of the cell.
fn tags_column_width() -> String {
    format!(
        "minmax(calc({LIST_TAG_MAX_WIDTH} + 3ch + var(--pwt-spacer-1) + 2 * var(--pwt-spacer-2)), 1fr)"
    )
}

fn render_tags(tags: &[String]) -> Html {
    render_guest_tags_limited(tags, LIST_TAGS, LIST_TAG_MAX_WIDTH, TagCount::Text)
}

/// How the guest list is presented.
#[derive(Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub enum ViewMode {
    /// Flat, sortable table.
    #[default]
    Flat,
    /// Tree grouped by remote.
    Tree,
}

#[derive(Clone, PartialEq, Properties)]
pub struct GuestPanel {}

impl GuestPanel {
    pub fn new() -> Self {
        yew::props!(Self {})
    }
}

impl Default for GuestPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl From<GuestPanel> for VNode {
    fn from(val: GuestPanel) -> Self {
        VComp::new::<LoadableComponentMaster<GuestPanelComp>>(Rc::new(val), None).into()
    }
}

/// One guest row: a guest resource together with the remote it lives on (the
/// remote is not part of [`Resource`] itself).
#[derive(Clone, PartialEq)]
pub struct GuestEntry {
    pub remote: String,
    pub resource: Resource,
}

impl GuestEntry {
    fn key(&self) -> Key {
        Key::from(self.resource.global_id())
    }

    fn guest_type(&self) -> GuestType {
        match &self.resource {
            Resource::PveLxc(_) => GuestType::Lxc,
            _ => GuestType::Qemu,
        }
    }

    fn vmid(&self) -> u32 {
        match &self.resource {
            Resource::PveQemu(r) => r.vmid,
            Resource::PveLxc(r) => r.vmid,
            _ => 0,
        }
    }

    fn template(&self) -> bool {
        match &self.resource {
            Resource::PveQemu(r) => r.template,
            Resource::PveLxc(r) => r.template,
            _ => false,
        }
    }

    fn cpu(&self) -> f64 {
        match &self.resource {
            Resource::PveQemu(r) => r.cpu,
            Resource::PveLxc(r) => r.cpu,
            _ => 0.0,
        }
    }

    fn mem(&self) -> u64 {
        match &self.resource {
            Resource::PveQemu(r) => r.mem,
            Resource::PveLxc(r) => r.mem,
            _ => 0,
        }
    }

    fn maxmem(&self) -> u64 {
        match &self.resource {
            Resource::PveQemu(r) => r.maxmem,
            Resource::PveLxc(r) => r.maxmem,
            _ => 0,
        }
    }

    fn uptime(&self) -> u64 {
        match &self.resource {
            Resource::PveQemu(r) => r.uptime,
            Resource::PveLxc(r) => r.uptime,
            _ => 0,
        }
    }

    /// The used and total size of the root disk, if known; Proxmox VE reports no usage for
    /// virtual machines and stopped containers.
    fn disk_usage(&self) -> Option<(u64, u64)> {
        match &self.resource {
            Resource::PveLxc(r) if r.status == "running" && r.maxdisk > 0 => {
                Some((r.disk, r.maxdisk))
            }
            _ => None,
        }
    }

    /// The HA state, empty if the guest is not managed by HA.
    fn ha_state(&self) -> &str {
        match &self.resource {
            Resource::PveQemu(r) => r.ha_state.as_deref().unwrap_or_default(),
            Resource::PveLxc(r) => r.ha_state.as_deref().unwrap_or_default(),
            _ => "",
        }
    }

    /// The pool, empty if the guest is in none.
    fn pool(&self) -> &str {
        self.resource.as_resource_view().pool().unwrap_or_default()
    }

    fn tags(&self) -> &[String] {
        match &self.resource {
            Resource::PveQemu(r) => &r.tags,
            Resource::PveLxc(r) => &r.tags,
            _ => &[],
        }
    }

    fn node(&self) -> &str {
        self.resource.as_resource_view().node().unwrap_or("")
    }

    fn guest_info(&self) -> GuestInfo {
        GuestInfo {
            guest_type: self.guest_type(),
            vmid: self.vmid(),
        }
    }
}

/// Tree node for the grouped-by-remote view.
#[derive(Clone, PartialEq)]
enum GuestTreeNode {
    Root,
    /// A remote group header, with the number of its guests that match the filter.
    Remote {
        name: String,
        matching: usize,
        cluster: bool,
    },
    Guest(GuestEntry),
}

impl ExtractPrimaryKey for GuestTreeNode {
    fn extract_key(&self) -> Key {
        match self {
            GuestTreeNode::Root => Key::from("__root__"),
            GuestTreeNode::Remote { name, .. } => Key::from(format!("remote/{name}")),
            GuestTreeNode::Guest(entry) => entry.key(),
        }
    }
}

#[derive(PartialEq)]
pub enum ViewState {
    /// Confirm an action on the guest with the given key and remote. The remote is kept here, as
    /// the question names it even if the guest left the list meanwhile.
    Confirm(PowerAction, Key, String),
    /// Open the migration dialog for the given (remote, source-node, guest, guest name).
    Migrate(String, String, GuestInfo, String),
    Snapshots(String, GuestInfo, String, bool),
    /// Run a bulk action on the guests in scope when it was chosen.
    Bulk(BulkGuestAction, Rc<Vec<GuestEntry>>),
    /// The menu of a right click on the row of the guest with the given key, at the given position.
    RowMenu(Key, (i32, i32)),
}

/// What a control of a guest row, or an entry of its menu, does with the guest.
#[derive(Clone, Copy, PartialEq)]
pub enum RowAction {
    Power(PowerAction),
    Migrate,
    Snapshots,
    OpenGuest,
}

pub enum Msg {
    LoadFinished(Vec<RemoteResources>),
    Filter(String),
    SetViewMode(ViewMode),
    /// Carry out an action chosen in the row of the guest with the given key.
    RowAction(RowAction, Key),
    GuestAction(PowerAction, Key, bool),
    /// Show the progress of a started task, deriving the task base URL from the
    /// UPID's own remote so concurrent actions on different remotes can't clobber it.
    ShowTask(RemoteUpid),
    UpdateAcl(AclContext),
    Bulk(BulkGuestAction),
    /// Close the right-click menu if no other view replaced it.
    CloseRowMenu(Key, (i32, i32)),
}

#[doc(hidden)]
pub struct GuestPanelComp {
    state: LoadableComponentState<ViewState>,
    store: Store<GuestEntry>,
    tree_store: TreeStore<GuestTreeNode>,
    flat_columns: Rc<Vec<DataTableHeader<GuestEntry>>>,
    tree_columns: Rc<Vec<DataTableHeader<GuestTreeNode>>>,
    selection: Selection,
    filter: String,
    view_mode: PersistentState<ViewMode>,
    /// Whether the tree has been built at least once; the first build expands all
    /// remote groups, later rebuilds preserve the user's expand/collapse state.
    tree_built: bool,
    /// Number of remotes seen in the last load, to tell "no remotes" apart from
    /// "remotes present, but no guests" in the empty state.
    remote_count: usize,
    /// The remotes with two or more nodes, between which intra-cluster migration is possible.
    cluster_remotes: BTreeSet<String>,
    /// Remotes that could not be queried, surfaced as a non-blocking banner.
    failed_remotes: Vec<String>,
    /// The folder page that shows the list, which limits it to the folder's subtree.
    folder: Option<String>,
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
}

pwt::impl_deref_mut_property!(GuestPanelComp, state, LoadableComponentState<ViewState>);

impl GuestPanelComp {
    /// The terms of the filter, all of which must match, as the filter narrows the list.
    fn filter_terms(&self) -> Vec<SearchTerm> {
        self.filter
            .split_whitespace()
            .map(SearchTerm::from)
            .collect()
    }

    fn apply_filter(&mut self) {
        if self.filter.is_empty() {
            self.store.set_filter(None);
            self.tree_store.set_filter(None);
        } else {
            let terms = self.filter_terms();
            let flat_terms = terms.clone();
            self.store
                .set_filter(move |entry: &GuestEntry| guest_matches(entry, &flat_terms));
            self.tree_store
                .set_filter(move |node: &GuestTreeNode| match node {
                    GuestTreeNode::Guest(entry) => guest_matches(entry, &terms),
                    // the groups count the matching guests
                    GuestTreeNode::Remote { matching, .. } => *matching > 0,
                    GuestTreeNode::Root => true,
                });
        }
        if *self.view_mode == ViewMode::Tree {
            self.build_tree();
        }
    }

    /// Builds the tree, with the number of guests that match the filter in each group. The
    /// first build expands all groups, later ones keep them as the user expanded or collapsed
    /// them.
    fn build_tree(&mut self) {
        let tree = build_guest_tree(
            self.store.read().data(),
            &self.filter_terms(),
            &self.cluster_remotes,
            !self.tree_built,
        );
        self.tree_store.write().update_root_tree(tree);
        self.tree_built = true;
    }
}

impl LoadableComponent for GuestPanelComp {
    type Properties = GuestPanel;
    type Message = Msg;
    type ViewState = ViewState;

    fn create(ctx: &LoadableComponentContext<Self>) -> Self {
        ctx.link().repeated_load(RELOAD_INTERVAL_MS);

        // root stays hidden so the remote groups are the top-level rows
        let tree_store = TreeStore::new().view_root(false);

        let (acl_context, _acl_context_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .expect("acl context not present");

        Self {
            state: LoadableComponentState::new(),
            store: Store::with_extract_key(|entry: &GuestEntry| entry.key()),
            tree_columns: tree_columns(ctx.link().clone(), tree_store.clone(), acl_context.clone()),
            tree_store,
            flat_columns: flat_columns(ctx.link().clone(), acl_context.clone()),
            selection: Selection::new(),
            filter: String::new(),
            view_mode: PersistentState::new(StorageLocation::local("VirtualGuestsViewMode")),
            tree_built: false,
            remote_count: 0,
            cluster_remotes: BTreeSet::new(),
            failed_remotes: Vec::new(),
            folder: crate::folders::FolderScope::of(ctx.link()),
            acl_context,
            _acl_context_handle,
        }
    }

    fn update(&mut self, ctx: &LoadableComponentContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::LoadFinished(remotes) => {
                self.remote_count = remotes.len();
                let mut entries = Vec::new();
                let mut node_counts: BTreeMap<String, usize> = BTreeMap::new();
                let mut failed = Vec::new();
                for remote_resources in remotes {
                    let RemoteResources {
                        remote,
                        error,
                        resources,
                    } = remote_resources;
                    if error.is_some() {
                        failed.push(remote.clone());
                    }
                    for resource in resources {
                        match resource {
                            Resource::PveQemu(_) | Resource::PveLxc(_) => {
                                entries.push(GuestEntry {
                                    remote: remote.clone(),
                                    resource,
                                });
                            }
                            Resource::PveNode(node) if !node.node.is_empty() => {
                                *node_counts.entry(remote.clone()).or_default() += 1;
                            }
                            _ => {}
                        }
                    }
                }
                self.cluster_remotes = node_counts
                    .into_iter()
                    .filter_map(|(remote, count)| (count >= 2).then_some(remote))
                    .collect();
                self.failed_remotes = failed;
                // the filter is kept across set_data
                self.store.set_data(entries);
                // only (re)build the tree when it is the active view; in flat mode the work would
                // be discarded
                if *self.view_mode == ViewMode::Tree {
                    self.build_tree();
                }
            }
            Msg::Filter(text) => {
                self.filter = text;
                self.apply_filter();
            }
            Msg::SetViewMode(mode) => {
                self.view_mode.update(mode);
                if mode == ViewMode::Tree {
                    self.build_tree();
                }
            }
            Msg::UpdateAcl(acl_context) => {
                let link = ctx.link().clone();
                self.flat_columns = flat_columns(link.clone(), acl_context.clone());
                self.tree_columns =
                    tree_columns(link, self.tree_store.clone(), acl_context.clone());
                self.acl_context = acl_context;
            }
            Msg::ShowTask(upid) => {
                // derive the base URL from the UPID's own remote, so an action on
                // another remote that ran concurrently cannot point the task
                // viewer at the wrong remote
                self.set_task_base_url(format!("/pve/remotes/{}/tasks", upid.remote()).into());
                ctx.link().show_task_progress(upid.to_string());
            }
            Msg::RowAction(action, key) => {
                let Some(entry) = self.store.read().lookup_record(&key).cloned() else {
                    return false;
                };
                let remote = entry.remote.clone();
                let name = entry.resource.name().to_string();
                let view_state = match action {
                    RowAction::Power(action) => ViewState::Confirm(action, key, remote),
                    RowAction::Migrate => ViewState::Migrate(
                        remote,
                        entry.node().to_string(),
                        entry.guest_info(),
                        name,
                    ),
                    RowAction::Snapshots => {
                        ViewState::Snapshots(remote, entry.guest_info(), name, entry.template())
                    }
                    RowAction::OpenGuest => {
                        // closes the menu of a right click, which a dialog would replace
                        ctx.link().change_view(None);
                        navigate_to(ctx.link(), &remote, Some(&entry.resource));
                        return false;
                    }
                };
                ctx.link().change_view(Some(view_state));
            }
            Msg::GuestAction(action, key, overrule_shutdown) => {
                let Some(entry) = self.store.read().lookup_record(&key).cloned() else {
                    return false;
                };
                let link = ctx.link().clone();
                ctx.link().spawn(async move {
                    match action
                        .run(
                            &entry.remote,
                            entry.node(),
                            entry.guest_info(),
                            overrule_shutdown,
                        )
                        .await
                    {
                        Ok(upid) => link.send_message(Msg::ShowTask(upid)),
                        Err(err) => link.show_error(tr!("Error"), crate::error_text(&err), true),
                    }
                });
            }
            Msg::Bulk(action) => {
                let guests = Rc::new(self.store.read().data().to_vec());
                ctx.link()
                    .change_view(Some(ViewState::Bulk(action, guests)));
            }
            Msg::CloseRowMenu(key, position) => {
                if self.dialog_state() == Some(&ViewState::RowMenu(key, position)) {
                    ctx.link().change_view(None);
                }
                return false;
            }
        }
        true
    }

    fn toolbar(&self, ctx: &LoadableComponentContext<Self>) -> Option<Html> {
        let link = ctx.link();
        let total = self.store.data_len();
        let shown = self.store.filtered_data_len();
        let count_text = if shown == total {
            tr!("{n} Guest" | "{n} Guests" % total)
        } else {
            tr!(
                "{0} out of {1} Guest" | "{0} out of {1} Guests" % total,
                shown,
                total
            )
        };
        // reserve room for the widest (plural) count string at the total's
        // magnitude so typing in the filter doesn't reflow the toolbar
        let count_reserve = tr!(
            "{0} out of {1} Guest" | "{0} out of {1} Guests" % 2,
            total,
            total
        )
        .chars()
        .count()
            + 2;
        let mode = *self.view_mode;
        let flat_active = mode == ViewMode::Flat;
        let tree_active = mode == ViewMode::Tree;
        let empty = total == 0;
        let migrate_extra = self
            .cluster_remotes
            .is_empty()
            .then(|| tr!("Migration requires a remote with at least two nodes"));
        let bulk_menu = {
            let guests = self.store.read();
            crate::pve::bulk_action_menu(link.callback(Msg::Bulk), |action| {
                bulk_action_disabled_reason(
                    &self.acl_context,
                    guests.data(),
                    action,
                    migrate_extra.as_deref(),
                )
            })
        };
        let bulk_actions = MenuButton::new(tr!("Bulk Actions"))
            .icon_class("fa fa-ellipsis-v")
            .disabled(empty)
            .menu(bulk_menu);
        // a tooltip would cover the opened menu, so only the disabled button gets one
        let bulk_actions: Html = if empty {
            Tooltip::new(bulk_actions)
                .tip(tr!("No guests available"))
                .into()
        } else {
            bulk_actions.into()
        };
        let view_toggle = SegmentedButton::new()
            .aria_label(tr!("View mode"))
            .with_button(
                Button::new(tr!("List"))
                    .icon_class("fa fa-list-ul")
                    .class(flat_active.then_some(ColorScheme::Primary))
                    .pressed(flat_active)
                    .attribute("aria-pressed", if flat_active { "true" } else { "false" })
                    .on_activate(link.callback(|_| Msg::SetViewMode(ViewMode::Flat))),
            )
            .with_button(
                Button::new(tr!("Tree"))
                    .icon_class("fa fa-sitemap")
                    .class(tree_active.then_some(ColorScheme::Primary))
                    .pressed(tree_active)
                    .attribute("aria-pressed", if tree_active { "true" } else { "false" })
                    .on_activate(link.callback(|_| Msg::SetViewMode(ViewMode::Tree))),
            );

        Some(
            Toolbar::new()
                .border_bottom(true)
                .with_child(
                    Field::new()
                        .value(self.filter.clone())
                        .attribute("aria-label", AttrValue::from(tr!("Filter guests")))
                        .with_trigger(
                            Trigger::new(if self.filter.is_empty() {
                                ""
                            } else {
                                "fa fa-times"
                            })
                            .tip(tr!("Clear filter"))
                            .attribute("aria-label", AttrValue::from(tr!("Clear filter")))
                            .on_activate(link.callback(|_| Msg::Filter(String::new()))),
                            true,
                        )
                        .placeholder(tr!("Filter"))
                        .on_input(link.callback(Msg::Filter)),
                )
                .with_child(
                    Container::new()
                        .style("min-width", format!("{count_reserve}ch"))
                        .with_child(count_text),
                )
                .with_child(bulk_actions)
                .with_flex_spacer()
                .with_child(view_toggle)
                .with_child(Button::refresh(self.loading()).on_activate({
                    let link = link.clone();
                    move |_| link.send_reload()
                }))
                .into(),
        )
    }

    fn main_view(&self, ctx: &LoadableComponentContext<Self>) -> Html {
        let total = self.store.data_len();
        let visible = self.store.filtered_data_len();

        let mut column = Column::new().class(FlexFit);
        if !self.failed_remotes.is_empty() {
            column.add_child(failed_remotes_banner(&self.failed_remotes));
        }

        if self.loading() && total == 0 {
            // initial load in flight: show a centered spinner instead of a
            // misleading "no guests" message
            column.add_child(
                Column::new()
                    .class(FlexFit)
                    .class(JustifyContent::Center)
                    .class(AlignItems::Center)
                    .with_child(Container::from_tag("i").class("pwt-loading-icon")),
            );
            return column.into();
        }

        let on_row_menu = {
            let link = ctx.link().clone();
            let store = self.store.clone();
            move |event: &mut DataTableMouseEvent| {
                // the remote groups of the tree keep the menu of the browser
                if store.read().lookup_record(&event.record_key).is_none() {
                    return;
                }
                event.prevent_default();
                event.stop_propagation();
                let position = (event.client_x(), event.client_y());
                link.change_view(Some(ViewState::RowMenu(event.record_key.clone(), position)));
            }
        };
        let table: Html = match *self.view_mode {
            ViewMode::Flat => DataTable::new(self.flat_columns.clone(), self.store.clone())
                .selection(self.selection.clone())
                .striped(true)
                .hover(true)
                .on_row_context_click(on_row_menu)
                .class(FlexFit)
                .into(),
            ViewMode::Tree => DataTable::new(self.tree_columns.clone(), self.tree_store.clone())
                .selection(self.selection.clone())
                .hover(true)
                .on_row_context_click(on_row_menu)
                .class(FlexFit)
                .into(),
        };
        column.add_child(table);

        let state = (visible == 0).then(|| {
            // DataTable has no placeholder in this toolkit version, so render an
            // explicit, centered empty state that tells the three cases apart.
            if self.remote_count == 0 {
                // only the remotes the user may see count, so a user who may not add remotes
                // could not act on a hint to add one
                let hint = if self
                    .acl_context
                    .check_privs(&["resource"], PRIV_RESOURCE_MODIFY)
                {
                    tr!(
                        "Add a Proxmox VE remote under Remotes > Configuration to see its guests here."
                    )
                } else {
                    tr!(
                        "Ask an administrator to add a Proxmox VE remote or to grant you access to one, or log in as a user who may add remotes."
                    )
                };
                empty_state("server", tr!("No remotes available"), hint)
            } else if total == 0 {
                empty_state(
                    "desktop",
                    tr!("No guests found"),
                    tr!("None of the connected remotes have any virtual machines or containers."),
                )
            } else {
                empty_state(
                    "search",
                    tr!("No matching guests"),
                    tr!("No guest matches the current filter."),
                )
            }
        });
        // The table stays in place while it shows nothing, so that it keeps its columns, sort order
        // and widths. yew matches children without a key from the end, so an explanation added
        // only when shown would take the place of the table, which would then be created anew.
        column.add_optional_child(state);
        column.into()
    }

    fn dialog_view(
        &self,
        ctx: &LoadableComponentContext<Self>,
        view_state: &Self::ViewState,
    ) -> Option<Html> {
        match view_state {
            ViewState::Confirm(action, key, remote) => {
                let store = self.store.read();
                let entry = store.lookup_record(key);
                let label = entry
                    .map(|entry| render_resource_name(&entry.resource, false))
                    .unwrap_or_else(|| key.to_string());
                let mut dialog = ConfirmGuestAction::new(
                    *action,
                    label,
                    remote.clone(),
                    {
                        let link = ctx.link().clone();
                        let key = key.clone();
                        move |(action, overrule)| {
                            link.send_message(Msg::GuestAction(action, key.clone(), overrule))
                        }
                    },
                    ctx.link().change_view_callback(|_| None),
                );
                if let Some(entry) = entry {
                    dialog = dialog.can_overrule_shutdown(PowerAction::can_overrule_shutdown(
                        &entry.resource.as_resource_view(),
                    ));
                }
                Some(dialog.into())
            }
            ViewState::Migrate(remote, source_node, guest_info, name) => Some(
                MigrateWindow::new(remote.clone(), *guest_info, name.clone())
                    .source_node(AttrValue::from(source_node.clone()))
                    .on_close(ctx.link().change_view_callback(|_| None))
                    .on_submit({
                        let link = ctx.link().clone();
                        move |upid: RemoteUpid| link.send_message(Msg::ShowTask(upid))
                    })
                    .into(),
            ),
            ViewState::Snapshots(remote, guest_info, name, template) => Some(
                SnapshotWindow::dialog(remote.clone(), *guest_info, name.clone(), *template)
                    .on_close(ctx.link().change_view_callback(|_| None))
                    .into(),
            ),
            ViewState::Bulk(action, guests) => Some(
                BulkActionWindow::new(
                    *action,
                    guests.clone(),
                    ctx.link().change_view_callback(|_| None),
                )
                .show_remote(true)
                .on_sent({
                    let link = ctx.link().clone();
                    move |_| link.send_reload()
                })
                .on_task(ctx.link().callback(Msg::ShowTask))
                .into(),
            ),
            ViewState::RowMenu(key, position) => {
                let store = self.store.read();
                let entry = store.lookup_record(key)?;
                let menu = row_actions(ctx.link(), &self.acl_context, entry).menu(true);
                let (x, y) = *position;
                let key = key.clone();
                Some(
                    menu.at_position(x, y)
                        .on_close(
                            ctx.link()
                                .callback(move |_| Msg::CloseRowMenu(key.clone(), (x, y))),
                        )
                        .into(),
                )
            }
        }
    }

    fn load(
        &self,
        ctx: &LoadableComponentContext<Self>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>>>> {
        let link = ctx.link().clone();
        let folder = self.folder.clone();
        Box::pin(async move {
            // Fetch all resources and filter to guests client-side (below). We
            // deliberately avoid a `search` filter like "type:qemu type:lxc": the
            // server drops remotes with no matching resources, which would also
            // drop failed/unreachable remotes and silently break the
            // failed-remotes banner. A future API taking a typed list of
            // resource-types would let us narrow to guests server-side (the
            // search is left empty, so failed remotes are still returned).
            // `None` lets the server apply its default cache max-age.
            let remotes = crate::pdm_client()
                .resources(None, None, folder.as_deref())
                .await
                .map_err(crate::shown_error)?;
            link.send_message(Msg::LoadFinished(remotes));
            Ok(())
        })
    }
}

fn failed_remotes_banner(failed: &[String]) -> Html {
    Row::new()
        .padding(2)
        .gap(2)
        .class(AlignItems::Center)
        // on a ground of its own, so that it does not read as a part of the toolbar above it
        .class(ColorScheme::WarningContainer)
        .class("pwt-default-colors")
        // status live region for the unreachable-remotes warning
        .attribute("role", "status")
        .with_child(Fa::new("exclamation-triangle"))
        .with_child(tr!("Could not query some remotes: {0}", failed.join(", ")))
        .into()
}

/// Build the Remote->Guest tree, each remote with the number of its guests that match `terms`.
/// `expand` should only be true on the first build; on rebuilds the remote nodes are left at their
/// default so `update_root_tree` can restore the user's manual expand/collapse state (forcing them
/// open every reload would otherwise undo a collapse).
fn build_guest_tree(
    entries: &[GuestEntry],
    terms: &[SearchTerm],
    cluster_remotes: &BTreeSet<String>,
    expand: bool,
) -> KeyedSlabTree<GuestTreeNode> {
    let mut by_remote: BTreeMap<String, Vec<GuestEntry>> = BTreeMap::new();
    for entry in entries {
        by_remote
            .entry(entry.remote.clone())
            .or_default()
            .push(entry.clone());
    }

    let mut tree = KeyedSlabTree::new();
    let mut root = tree.set_root(GuestTreeNode::Root);
    for (remote, mut guests) in by_remote {
        guests.sort_by_key(|guest| guest.vmid());
        let matching = guests
            .iter()
            .filter(|guest| guest_matches(guest, terms))
            .count();
        let cluster = cluster_remotes.contains(&remote);
        let mut remote_node = root.append(GuestTreeNode::Remote {
            name: remote,
            matching,
            cluster,
        });
        if expand {
            remote_node.set_expanded(true);
        }
        for guest in guests {
            remote_node.append(GuestTreeNode::Guest(guest));
        }
    }
    // the synthetic root is hidden (view_root(false)) but must stay expanded for
    // its remote children to render
    root.set_expanded(true);
    tree
}

fn guest_matches(entry: &GuestEntry, terms: &[SearchTerm]) -> bool {
    let guest = entry.resource.as_resource_view();
    resource_matches_filter(&guest, &entry.remote, true, terms)
}

// --- shared cell renderers, used by both the flat and the tree columns ---

fn guest_label(entry: &GuestEntry) -> Html {
    render_tree_column(
        render_status_icon(&entry.resource).into(),
        entry.resource.name().to_string(),
    )
    .with_optional_child(
        entry
            .resource
            .as_resource_view()
            .lock()
            .map(render_guest_lock),
    )
    .into()
}

fn status_html(entry: &GuestEntry) -> Html {
    // like the resource tree, which shows a template icon instead of the status
    if entry.template() {
        return tr!("Template").into();
    }
    guest_status_label(entry.resource.status()).into()
}

// Like Proxmox VE, show no usage for guests that do not run, as it would read as measured.
fn cpu_html(entry: &GuestEntry) -> Html {
    if entry.uptime() == 0 {
        return html! {};
    }
    rrd_value_renderer::render_cpu_usage(&entry.cpu()).into()
}

fn mem_html(entry: &GuestEntry) -> Html {
    if entry.uptime() == 0 {
        return html! {};
    }
    tr!(
        "{0} of {1}",
        HumanByte::from(entry.mem()),
        HumanByte::from(entry.maxmem())
    )
    .into()
}

fn disk_html(entry: &GuestEntry) -> Html {
    match entry.disk_usage() {
        Some((used, total)) => {
            tr!("{0} of {1}", HumanByte::from(used), HumanByte::from(total)).into()
        }
        None => html! {},
    }
}

fn uptime_html(entry: &GuestEntry) -> Html {
    let uptime = entry.uptime();
    if uptime == 0 {
        String::from("-").into()
    } else {
        format_duration_human(uptime as f64).into()
    }
}

/// The width of the actions column: three icons and the menu button, which have their own spacing,
/// so the cells have no padding of their own.
const ACTIONS_WIDTH: &str = "128px";

fn row_actions<'a>(
    link: &LoadableComponentScope<GuestPanelComp>,
    acl: &AclContext,
    entry: &'a GuestEntry,
) -> GuestRowActions<'a> {
    let may_open = acl.check_privs(&["resource", &entry.remote], PRIV_RESOURCE_AUDIT);
    let open_blocked = blocked_reason((!may_open).then_some("Resource.Audit"), None);
    let key = entry.key();
    let on_action = link.callback(move |action| Msg::RowAction(action, key.clone()));
    // Opened right in the click or key press: a window opened from a later update makes Firefox
    // run that update's task queue again while it is still running, which breaks all menus.
    let on_console = {
        let link = link.clone();
        let remote = entry.remote.clone();
        let node = entry.node().to_string();
        let guest_info = entry.guest_info();
        Callback::from(move |novnc| {
            link.change_view(None);
            open_guest_console(&remote, &node, guest_info, novnc);
        })
    };
    let on_open_pve_ui = {
        let link = link.clone();
        let remote = entry.remote.clone();
        let node = entry.node().to_string();
        let local_id = entry.resource.id();
        Callback::from(move |_| {
            link.change_view(None);
            if let Some(url) = get_deep_url(&link, &remote, Some(&node), &local_id) {
                let _ = window().open_with_url(&url.href());
            }
        })
    };
    GuestRowActions::new(
        entry.resource.as_resource_view(),
        acl,
        &entry.remote,
        entry.vmid(),
        on_action.reform(RowAction::Power),
        on_action.reform(|_| RowAction::Migrate),
        on_open_pve_ui,
    )
    .with_open_guest(open_blocked, on_action.reform(|_| RowAction::OpenGuest))
    .with_console(None, on_console)
    .with_snapshots(on_action.reform(|_| RowAction::Snapshots))
}

fn flat_columns(
    link: LoadableComponentScope<GuestPanelComp>,
    acl: AclContext,
) -> Rc<Vec<DataTableHeader<GuestEntry>>> {
    Rc::new(vec![
        DataTableColumn::new(tr!("Name"))
            .width("minmax(150px, 2fr)")
            .render(|entry: &GuestEntry| guest_label(entry))
            .sorter(|a: &GuestEntry, b: &GuestEntry| a.resource.name().cmp(b.resource.name()))
            .into(),
        DataTableColumn::new(tr!("ID"))
            .width("70px")
            .get_property_owned(|entry: &GuestEntry| entry.vmid())
            .into(),
        DataTableColumn::new(tr!("Status"))
            .width("90px")
            .render(|entry: &GuestEntry| status_html(entry))
            .sorter(|a: &GuestEntry, b: &GuestEntry| {
                (a.template(), a.resource.status()).cmp(&(b.template(), b.resource.status()))
            })
            .into(),
        DataTableColumn::new(tr!("HA State"))
            .width("100px")
            .hidden(true)
            .get_property(|entry: &GuestEntry| entry.ha_state())
            .into(),
        DataTableColumn::new(tr!("Actions"))
            .width(ACTIONS_WIDTH)
            .render_cell(move |args: &mut DataTableCellRenderArgs<GuestEntry>| {
                args.add_class("pwt-px-0");
                row_actions(&link, &acl, args.record()).controls()
            })
            .into(),
        DataTableColumn::new(tr!("Remote"))
            .width("minmax(80px, 140px)")
            .get_property(|entry: &GuestEntry| entry.remote.as_str())
            // override the get_property sorter to group by remote, then VMID
            .sorter(|a: &GuestEntry, b: &GuestEntry| {
                a.remote.cmp(&b.remote).then(a.vmid().cmp(&b.vmid()))
            })
            .sort_order(true)
            .into(),
        DataTableColumn::new(tr!("Node"))
            .width("minmax(80px, 140px)")
            .get_property(|entry: &GuestEntry| entry.node())
            .into(),
        DataTableColumn::new(tr!("Pool"))
            .width("minmax(80px, 140px)")
            .hidden(true)
            .get_property(|entry: &GuestEntry| entry.pool())
            .into(),
        DataTableColumn::new(tr!("Tags"))
            .width(tags_column_width())
            .render(|entry: &GuestEntry| render_tags(entry.tags()))
            .into(),
        DataTableColumn::new(tr!("CPU Usage"))
            .width("110px")
            .justify("right")
            .sorter(|a: &GuestEntry, b: &GuestEntry| a.cpu().total_cmp(&b.cpu()))
            .render(|entry: &GuestEntry| cpu_html(entry))
            .into(),
        DataTableColumn::new(tr!("Memory Usage"))
            .width("minmax(150px, 185px)")
            .sorter(|a: &GuestEntry, b: &GuestEntry| a.mem().cmp(&b.mem()))
            .render(|entry: &GuestEntry| mem_html(entry))
            .into(),
        DataTableColumn::new(tr!("Disk Usage"))
            .width("minmax(150px, 185px)")
            .hidden(true)
            .sorter(|a: &GuestEntry, b: &GuestEntry| a.disk_usage().cmp(&b.disk_usage()))
            .render(|entry: &GuestEntry| disk_html(entry))
            .into(),
        DataTableColumn::new(tr!("Uptime"))
            .width("minmax(100px, 125px)")
            .sorter(|a: &GuestEntry, b: &GuestEntry| a.uptime().cmp(&b.uptime()))
            .render(|entry: &GuestEntry| uptime_html(entry))
            .into(),
    ])
}

fn tree_columns(
    link: LoadableComponentScope<GuestPanelComp>,
    store: TreeStore<GuestTreeNode>,
    acl: AclContext,
) -> Rc<Vec<DataTableHeader<GuestTreeNode>>> {
    Rc::new(vec![
        DataTableColumn::new(tr!("Name"))
            .width("minmax(150px, 2fr)")
            .tree_column(store)
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => guest_label(entry),
                GuestTreeNode::Remote {
                    name,
                    matching,
                    cluster,
                } => render_tree_column(
                    Fa::new(remote_icon(RemoteType::Pve, *cluster)).into(),
                    format!("{name} ({matching})"),
                )
                .into(),
                GuestTreeNode::Root => html! {},
            })
            .into(),
        DataTableColumn::new(tr!("ID"))
            .width("70px")
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => html! { {entry.vmid()} },
                _ => html! {},
            })
            .into(),
        DataTableColumn::new(tr!("Status"))
            .width("90px")
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => status_html(entry),
                _ => html! {},
            })
            .into(),
        DataTableColumn::new(tr!("HA State"))
            .width("100px")
            .hidden(true)
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => html! { {entry.ha_state()} },
                _ => html! {},
            })
            .into(),
        DataTableColumn::new(tr!("Actions"))
            .width(ACTIONS_WIDTH)
            .render_cell(move |args: &mut DataTableCellRenderArgs<GuestTreeNode>| {
                args.add_class("pwt-px-0");
                match args.record() {
                    GuestTreeNode::Guest(entry) => row_actions(&link, &acl, entry).controls(),
                    _ => html! {},
                }
            })
            .into(),
        DataTableColumn::new(tr!("Node"))
            .width("minmax(80px, 140px)")
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => html! { {entry.node()} },
                _ => html! {},
            })
            .into(),
        DataTableColumn::new(tr!("Pool"))
            .width("minmax(80px, 140px)")
            .hidden(true)
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => html! { {entry.pool()} },
                _ => html! {},
            })
            .into(),
        DataTableColumn::new(tr!("Tags"))
            .width(tags_column_width())
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => render_tags(entry.tags()),
                _ => html! {},
            })
            .into(),
        DataTableColumn::new(tr!("CPU Usage"))
            .width("110px")
            .justify("right")
            .sorter(|a: &GuestTreeNode, b: &GuestTreeNode| match (a, b) {
                (GuestTreeNode::Guest(a), GuestTreeNode::Guest(b)) => a.cpu().total_cmp(&b.cpu()),
                _ => std::cmp::Ordering::Equal,
            })
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => cpu_html(entry),
                _ => html! {},
            })
            .into(),
        DataTableColumn::new(tr!("Memory Usage"))
            .width("minmax(150px, 185px)")
            .sorter(|a: &GuestTreeNode, b: &GuestTreeNode| match (a, b) {
                (GuestTreeNode::Guest(a), GuestTreeNode::Guest(b)) => a.mem().cmp(&b.mem()),
                _ => std::cmp::Ordering::Equal,
            })
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => mem_html(entry),
                _ => html! {},
            })
            .into(),
        DataTableColumn::new(tr!("Disk Usage"))
            .width("minmax(150px, 185px)")
            .hidden(true)
            .sorter(|a: &GuestTreeNode, b: &GuestTreeNode| match (a, b) {
                (GuestTreeNode::Guest(a), GuestTreeNode::Guest(b)) => {
                    a.disk_usage().cmp(&b.disk_usage())
                }
                _ => std::cmp::Ordering::Equal,
            })
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => disk_html(entry),
                _ => html! {},
            })
            .into(),
        DataTableColumn::new(tr!("Uptime"))
            .width("minmax(100px, 125px)")
            .render(|node: &GuestTreeNode| match node {
                GuestTreeNode::Guest(entry) => uptime_html(entry),
                _ => html! {},
            })
            .into(),
    ])
}
