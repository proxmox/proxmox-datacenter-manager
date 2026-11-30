use core::convert::From;
use std::{collections::BTreeMap, rc::Rc};

use gloo_utils::window;
use proxmox_deb_version::Version;
use yew::{
    prelude::Html,
    virtual_dom::{Key, VComp, VNode},
};

use proxmox_yew_comp::{
    AclContext, BulkGuestAction, LoadableComponent, LoadableComponentContext,
    LoadableComponentMaster, LoadableComponentScope, LoadableComponentScopeExt,
    LoadableComponentState, bulk_guest_action_menu,
};
use pwt::css::{AlignItems, FlexFit, FontStyle, JustifyContent};
use pwt::props::{ContainerBuilder, CssBorderBuilder, ExtractPrimaryKey, WidgetBuilder};
use pwt::state::{
    KeyedSlabTree, KeyedSlabTreeNodeRef, NavigationContext, NavigationContextExt, Selection,
    TreeStore,
};
use pwt::widget::{
    ActionIcon, Column, Container, Fa, Row, Toolbar, Tooltip, Trigger,
    data_table::{DataTable, DataTableColumn, DataTableHeader, DataTableMouseEvent},
    form::Field,
    menu::MenuButton,
};
use pwt::{prelude::*, widget::Button};

use pdm_api_types::{
    PRIV_SYS_CONSOLE, RemoteUpid,
    resource::{AsResourceView, PveNodeResource, PveResource, Resource},
};
use pdm_search::SearchTerm;

use crate::{
    get_deep_url,
    guests::GuestEntry,
    renderer::{
        lines, render_resource_extra_info, render_resource_name, render_status_icon,
        render_tree_column,
    },
    widget::{BulkActionWindow, MigrateWindow, bulk_action_disabled_reason},
};

use super::{
    ConfirmGuestAction, GuestInfo, GuestRowActions, PowerAction, PowerActionExt, action_tooltip,
    utils,
};

#[derive(Clone, PartialEq)]
pub enum PveTreeNode {
    Root,
    Resource(PveResource),
}

impl ExtractPrimaryKey for PveTreeNode {
    fn extract_key(&self) -> Key {
        Key::from(match self {
            PveTreeNode::Root => "__root__",
            PveTreeNode::Resource(resource) => resource.as_resource_view().global_id(),
        })
    }
}

impl PveTreeNode {
    fn get_path(&self) -> String {
        match self {
            PveTreeNode::Root => "datacenter".to_string(),
            PveTreeNode::Resource(resource) => match resource {
                PveResource::Node(node) => format!("node+{}", node.node),
                PveResource::Lxc(lxc) => format!("guest+{}", lxc.vmid),
                PveResource::Qemu(qemu) => format!("guest+{}", qemu.vmid),
                PveResource::Storage(storage) => {
                    format!("storage+{}+{}", storage.node, storage.storage)
                }
                PveResource::Network(network) => format!("network+{}", network.name()),
            },
        }
    }
}

#[derive(PartialEq, Properties)]
pub struct PveTree {
    remote: String,

    resources: Rc<Vec<PveResource>>,

    loading: bool,

    on_select: Callback<PveTreeNode>,

    on_reload_click: Callback<()>,

    #[prop_or_default]
    pve_manager_versions: Rc<BTreeMap<String, Version>>,
}

impl PveTree {
    pub fn new(
        remote: String,
        resources: Rc<Vec<PveResource>>,
        loading: bool,
        on_select: impl Into<Callback<PveTreeNode>>,
        on_reload_click: impl Into<Callback<()>>,
    ) -> Self {
        yew::props!(Self {
            remote,
            resources,
            loading,
            on_select: on_select.into(),
            on_reload_click: on_reload_click.into(),
        })
    }

    pub fn pve_manager_versions(mut self, versions: Rc<BTreeMap<String, Version>>) -> Self {
        self.pve_manager_versions = versions;
        self
    }
}

impl From<PveTree> for VNode {
    fn from(val: PveTree) -> Self {
        VComp::new::<LoadableComponentMaster<PveTreeComp>>(Rc::new(val), None).into()
    }
}

#[derive(PartialEq)]
pub enum ViewState {
    Confirm(PowerAction, String), // ID
    /// Open the migration dialog for the given guest, carrying its current node so the
    /// target-node selector can grey out (and reject) that entry, then its name for the title.
    MigrateWindow(GuestInfo, String, String),
    /// Run a bulk action on the guests in scope (whole remote when the node is `None`, or one
    /// node).
    Bulk(BulkGuestAction, Rc<Vec<GuestEntry>>, Option<String>),
    /// The menu of a right click on the guest with the given ID, at the given position.
    RowMenu(String, (i32, i32)),
}

pub enum Msg {
    Filter(String),
    GuestAction(PowerAction, String, bool), //ID
    KeySelected(Option<Key>),
    RouteChanged(String),
    UpdateAcl(AclContext),
    /// Choose a bulk action for the whole remote (`None`) or the guests of a node (`Some`).
    Bulk(BulkGuestAction, Option<String>),
    /// Close the right-click menu if no other view replaced it.
    CloseRowMenu(String, (i32, i32)),
}

pub struct PveTreeComp {
    state: LoadableComponentState<ViewState>,
    columns: Rc<Vec<DataTableHeader<PveTreeNode>>>,
    store: TreeStore<PveTreeNode>,
    loaded: bool,
    /// Whether a load of the remote finished, before which the root says that it is queried.
    queried: bool,
    /// Whether the remote lists at least two nodes (enables bulk migration).
    has_multiple_nodes: bool,
    filter: String,
    _nav_handle: ContextHandle<NavigationContext>,
    view_selection: Selection,
    pending_key: Option<Key>,
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
}

fn count_multiple_nodes(resources: &[PveResource]) -> bool {
    resources
        .iter()
        .filter(|resource| matches!(resource, PveResource::Node(node) if !node.node.is_empty()))
        .count()
        >= 2
}

fn route_key(remote: &str, path: &str) -> Key {
    if path == "_" || path == "datacenter" || path.is_empty() {
        Key::from("__root__")
    } else {
        Key::from(format!("remote/{remote}/{}", path.replace('+', "/")))
    }
}

pwt::impl_deref_mut_property!(PveTreeComp, state, LoadableComponentState<ViewState>);

impl PveTreeComp {
    fn load_tree(&mut self, ctx: &LoadableComponentContext<PveTreeComp>) {
        let remote = ctx.props().remote.clone();
        let resources = ctx.props().resources.as_ref();
        let mut tree = KeyedSlabTree::new();
        let mut root = tree.set_root(PveTreeNode::Root);
        for entry in resources {
            match entry {
                PveResource::Node(node_info) => {
                    let key = Key::from(node_info.id.as_str());

                    if let Some(mut node) = root.find_node_by_key_mut(&key) {
                        *node.record_mut() = PveTreeNode::Resource(entry.clone());
                    } else {
                        root.append(PveTreeNode::Resource(entry.clone()));
                    }
                }
                PveResource::Qemu(_) | PveResource::Lxc(_) | PveResource::Storage(_) => {
                    // PVE resources always have a node
                    let node = entry.as_resource_view().node().unwrap();
                    let node_id = format!("remote/{remote}/node/{node}");

                    let key = Key::from(node_id.as_str());
                    let mut node = match root.find_node_by_key_mut(&key) {
                        Some(node) => node,
                        None => root.append(create_empty_node(node_id)),
                    };

                    if !self.loaded {
                        node.set_expanded(true);
                    }
                    node.append(PveTreeNode::Resource(entry.clone()));
                }
                PveResource::Network(_) => {}
            }
        }
        if !self.loaded {
            root.set_expanded(true);
        }

        let cmp_guests = |template_a, template_b, vmid_a: u32, vmid_b: u32| -> std::cmp::Ordering {
            if template_a == template_b {
                vmid_a.cmp(&vmid_b)
            } else if template_a {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        };
        root.sort_by(true, |a, b| match (a, b) {
            (PveTreeNode::Root, PveTreeNode::Root) => std::cmp::Ordering::Equal,
            (PveTreeNode::Root, _) => std::cmp::Ordering::Less,
            (_, PveTreeNode::Root) => std::cmp::Ordering::Greater,
            (PveTreeNode::Resource(a), PveTreeNode::Resource(b)) => match (a, b) {
                (PveResource::Node(a), PveResource::Node(b)) => a.node.cmp(&b.node),
                (PveResource::Node(_), _) => std::cmp::Ordering::Less,
                (_, PveResource::Node(_)) => std::cmp::Ordering::Greater,
                (PveResource::Lxc(a), PveResource::Lxc(b)) => {
                    cmp_guests(a.template, b.template, a.vmid, b.vmid)
                }
                (PveResource::Lxc(_), PveResource::Qemu(_)) => std::cmp::Ordering::Less,
                (PveResource::Qemu(_), PveResource::Lxc(_)) => std::cmp::Ordering::Greater,
                (PveResource::Qemu(a), PveResource::Qemu(b)) => {
                    cmp_guests(a.template, b.template, a.vmid, b.vmid)
                }
                (PveResource::Lxc(_) | PveResource::Qemu(_), PveResource::Storage(_)) => {
                    std::cmp::Ordering::Less
                }
                (PveResource::Storage(_), PveResource::Lxc(_) | PveResource::Qemu(_)) => {
                    std::cmp::Ordering::Greater
                }
                (PveResource::Storage(a), PveResource::Storage(b)) => a.id.cmp(&b.id),
                (PveResource::Network(a), PveResource::Network(b)) => a.id().cmp(b.id()),
                (PveResource::Network(_), _) => std::cmp::Ordering::Greater,
                (_, PveResource::Network(_)) => std::cmp::Ordering::Less,
            },
        });
        let first_id = root
            .children()
            .next()
            .map(|c| c.key())
            .unwrap_or(Key::from("__root__"));
        self.store.write().update_root_tree(tree);
        self.store.write().set_view_root(true);
        if !self.loaded {
            self.loaded = true;
            let select_key = self
                .pending_key
                .take()
                .or_else(|| self.view_selection.selected_key())
                .unwrap_or_else(|| first_id.clone());
            let record = self
                .store
                .read()
                .lookup_node(&select_key)
                .map(|node| node.record().clone());
            if let Some(record) = record {
                self.view_selection.select(select_key);
                ctx.props().on_select.emit(record);
            } else {
                self.view_selection.select(first_id);
            }
        }
    }
}

fn get_base_url(remote: &str) -> AttrValue {
    format!("/pve/remotes/{remote}/tasks").into()
}

impl LoadableComponent for PveTreeComp {
    type Message = Msg;
    type Properties = PveTree;
    type ViewState = ViewState;

    fn create(ctx: &LoadableComponentContext<PveTreeComp>) -> Self {
        let mut tree = KeyedSlabTree::new();
        tree.set_root(PveTreeNode::Root);
        let store = TreeStore::new();
        store.write().update_root_tree(tree);

        let link = ctx.link();

        let view_selection = Selection::new().on_select(
            link.callback(|selection: Selection| Msg::KeySelected(selection.selected_key())),
        );

        let (_nav_ctx, _nav_handle) = ctx
            .link()
            .context::<NavigationContext>(Callback::from({
                let link = ctx.link().clone();
                move |nav_ctx: NavigationContext| {
                    let path = nav_ctx.path();
                    link.send_message(Msg::RouteChanged(path));
                }
            }))
            .unwrap();

        let pending_key = Some(route_key(&ctx.props().remote, &_nav_ctx.path()));

        let mut state = LoadableComponentState::new();
        state.set_task_base_url(get_base_url(&ctx.props().remote));

        let (acl_context, _acl_context_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .expect("acl context not present");

        let has_multiple_nodes = count_multiple_nodes(&ctx.props().resources);

        Self {
            state,
            columns: columns(
                link.clone(),
                store.clone(),
                ctx.props().remote.clone(),
                true,
                has_multiple_nodes,
                acl_context.clone(),
                Rc::clone(&ctx.props().pve_manager_versions),
            ),
            loaded: false,
            queried: false,
            has_multiple_nodes,
            store,
            filter: String::new(),
            _nav_handle,
            view_selection,
            pending_key,
            acl_context,
            _acl_context_handle,
        }
    }

    fn update(&mut self, ctx: &LoadableComponentContext<PveTreeComp>, msg: Self::Message) -> bool {
        let remote = &ctx.props().remote;
        match msg {
            Msg::GuestAction(action, id, overrule_shutdown) => {
                let remote = remote.clone();
                let store = self.store.read();
                let root = store.root();
                if root.is_none() {
                    return false;
                }
                let root = root.unwrap();
                let node = root.find_node_by_key(&Key::from(id.as_str()));
                if node.is_none() {
                    return false;
                }
                let node = node.unwrap();
                let record = node.record().clone();
                let link = ctx.link().clone();

                let PveTreeNode::Resource(resource) = record else {
                    return false;
                };
                let resource = resource.as_resource_view();

                let Some(guest_node) = resource.node().map(|n| n.to_string()) else {
                    return false;
                };
                let Some(vmid) = resource.vmid() else {
                    return false;
                };
                let Some(guest_type) = resource.guest_type() else {
                    return false;
                };

                let guest = GuestInfo::new(guest_type.into(), vmid);
                ctx.link().spawn(async move {
                    match action
                        .run(&remote, &guest_node, guest, overrule_shutdown)
                        .await
                    {
                        Ok(upid) => link.show_task_progress(upid.to_string()),
                        Err(err) => link.show_error(tr!("Error"), crate::error_text(&err), true),
                    }
                });
            }
            Msg::KeySelected(None) if !self.loaded => return false,
            Msg::KeySelected(key) => {
                let key = key.unwrap_or_else(|| Key::from("__root__"));
                if !self.loaded {
                    self.pending_key = Some(key.clone());
                }
                let record = self
                    .store
                    .read()
                    .lookup_node(&key)
                    .map(|node| node.record().clone());

                if let Some(record) = record {
                    if let Some(nav) = ctx.link().nav_context() {
                        let new_path = record.get_path();
                        let current_path = nav.path();
                        if current_path != new_path {
                            ctx.link().push_relative_route(&new_path);
                        }
                    }

                    ctx.props().on_select.emit(record);
                }
            }
            Msg::RouteChanged(path) => {
                let key = route_key(&ctx.props().remote, &path);
                if self.loaded {
                    self.view_selection.select(key);
                } else {
                    self.pending_key = Some(key);
                }
            }
            Msg::UpdateAcl(acl_context) => {
                self.acl_context = acl_context;
                self.columns = columns(
                    ctx.link().clone(),
                    self.store.clone(),
                    remote.clone(),
                    !self.queried,
                    self.has_multiple_nodes,
                    self.acl_context.clone(),
                    Rc::clone(&ctx.props().pve_manager_versions),
                );
            }
            Msg::Bulk(action, node) => {
                let guests = ctx
                    .props()
                    .resources
                    .iter()
                    .filter_map(|resource| {
                        let guest = match (resource, node.as_deref()) {
                            (PveResource::Qemu(qemu), None) => Resource::PveQemu(qemu.clone()),
                            (PveResource::Lxc(lxc), None) => Resource::PveLxc(lxc.clone()),
                            (PveResource::Qemu(qemu), Some(target)) if qemu.node == target => {
                                Resource::PveQemu(qemu.clone())
                            }
                            (PveResource::Lxc(lxc), Some(target)) if lxc.node == target => {
                                Resource::PveLxc(lxc.clone())
                            }
                            _ => return None,
                        };
                        Some(GuestEntry {
                            remote: remote.clone(),
                            resource: guest,
                        })
                    })
                    .collect();
                ctx.link()
                    .change_view(Some(ViewState::Bulk(action, Rc::new(guests), node)));
            }
            Msg::Filter(text) => {
                self.filter = text;
                // all terms must match, like in the guest list
                let terms: Vec<SearchTerm> = self
                    .filter
                    .split_whitespace()
                    .map(SearchTerm::from)
                    .collect();
                if terms.is_empty() {
                    self.store.set_filter(None);
                } else {
                    let remote = remote.clone();
                    self.store.set_filter(move |node: &PveTreeNode| match node {
                        PveTreeNode::Resource(
                            resource @ (PveResource::Lxc(_)
                            | PveResource::Qemu(_)
                            | PveResource::Storage(_)),
                        ) => utils::resource_matches_filter(
                            &resource.as_resource_view(),
                            &remote,
                            false,
                            &terms,
                        ),
                        // always show tree root node to ensure tree does not look odd.
                        // For now also always show all nodes (should we filter those without any
                        // matches for the node or for it's sub elements?
                        PveTreeNode::Root | PveTreeNode::Resource(PveResource::Node(_)) => true,
                        // don't show the networks
                        PveTreeNode::Resource(PveResource::Network(_)) => false,
                    });
                }
            }
            Msg::CloseRowMenu(id, position) => {
                if self.dialog_state() == Some(&ViewState::RowMenu(id, position)) {
                    ctx.link().change_view(None);
                }
                return false;
            }
        }
        true
    }

    fn changed(
        &mut self,
        ctx: &LoadableComponentContext<Self>,
        old_props: &Self::Properties,
    ) -> bool {
        let props = ctx.props();

        self.state.set_task_base_url(get_base_url(&props.remote));

        if props.resources != old_props.resources {
            self.load_tree(ctx);
        }

        // the columns only change with the remote and once the first load finished, whatever it
        // brought; rebuilding them on every load would re-render all rows
        let finished_load = !self.queried && old_props.loading && !props.loading;
        let has_multiple_nodes = count_multiple_nodes(&props.resources);
        if finished_load
            || has_multiple_nodes != self.has_multiple_nodes
            || props.remote != old_props.remote
            || props.pve_manager_versions != old_props.pve_manager_versions
        {
            self.queried |= finished_load;
            self.has_multiple_nodes = has_multiple_nodes;
            self.columns = columns(
                ctx.link().clone(),
                self.store.clone(),
                props.remote.clone(),
                !self.queried,
                self.has_multiple_nodes,
                self.acl_context.clone(),
                Rc::clone(&props.pve_manager_versions),
            );
        }

        true
    }

    fn main_view(&self, ctx: &LoadableComponentContext<PveTreeComp>) -> Html {
        let on_row_menu = {
            let link = ctx.link().clone();
            let store = self.store.clone();
            move |event: &mut DataTableMouseEvent| {
                let store = store.read();
                let is_guest = store.lookup_node(&event.record_key).is_some_and(|node| {
                    matches!(
                        node.record(),
                        PveTreeNode::Resource(PveResource::Qemu(_) | PveResource::Lxc(_))
                    )
                });
                // the other rows keep the menu of the browser
                if !is_guest {
                    return;
                }
                event.prevent_default();
                // a selection would open the panel of the guest
                event.stop_propagation();
                let position = (event.client_x(), event.client_y());
                let id = event.record_key.to_string();
                link.change_view(Some(ViewState::RowMenu(id, position)));
            }
        };
        let nav = DataTable::new(Rc::clone(&self.columns), self.store.clone())
            .selection(self.view_selection.clone())
            .striped(false)
            .borderless(true)
            .hover(true)
            .on_row_context_click(on_row_menu)
            .class(FlexFit)
            .show_header(false);

        let link = ctx.link();

        Column::new()
            .class(FlexFit)
            .with_child(
                Toolbar::new()
                    .border_bottom(true)
                    .with_child(
                        Row::new()
                            .class(AlignItems::Baseline)
                            .class(FontStyle::TitleMedium)
                            .gap(2)
                            .with_child(Fa::new("server"))
                            .with_child(tr!("Resources")),
                    )
                    .with_child(
                        Field::new()
                            .value(self.filter.clone())
                            .with_trigger(
                                // FIXME: add `with_optional_trigger` ?
                                Trigger::new(if !self.filter.is_empty() {
                                    "fa fa-times"
                                } else {
                                    ""
                                })
                                .on_activate(link.callback(|_| Msg::Filter(String::new()))),
                                true,
                            )
                            .placeholder(tr!("Filter"))
                            .on_input(link.callback(Msg::Filter)),
                    )
                    .with_flex_spacer()
                    .with_child(Button::refresh(ctx.props().loading).on_activate({
                        let on_reload_click = ctx.props().on_reload_click.clone();
                        move |_| {
                            on_reload_click.emit(());
                        }
                    })),
            )
            .with_child(nav)
            .into()
    }

    fn dialog_view(
        &self,
        ctx: &LoadableComponentContext<Self>,
        view_state: &Self::ViewState,
    ) -> Option<Html> {
        let props = ctx.props();
        match view_state {
            ViewState::Confirm(action, id) => {
                let store = self.store.read();
                let resource =
                    store.lookup_node(&Key::from(id.as_str())).and_then(|node| {
                        match node.record() {
                            PveTreeNode::Resource(resource) => Some(resource.clone()),
                            PveTreeNode::Root => None,
                        }
                    });
                let label = resource
                    .as_ref()
                    .map(|resource| render_resource_name(resource, false))
                    .unwrap_or_else(|| id.clone());
                let can_overrule_shutdown = resource.as_ref().is_none_or(|resource| {
                    PowerAction::can_overrule_shutdown(&resource.as_resource_view())
                });
                Some(
                    ConfirmGuestAction::new(
                        *action,
                        label,
                        props.remote.clone(),
                        {
                            let link = ctx.link().clone();
                            let id = id.clone();
                            move |(action, overrule)| {
                                link.send_message(Msg::GuestAction(action, id.clone(), overrule))
                            }
                        },
                        ctx.link().change_view_callback(|_| None),
                    )
                    .can_overrule_shutdown(can_overrule_shutdown)
                    .into(),
                )
            }
            ViewState::Bulk(action, guests, node) => Some(
                BulkActionWindow::new(
                    *action,
                    guests.clone(),
                    ctx.link().change_view_callback(|_| None),
                )
                .fixed_remote(AttrValue::from(props.remote.clone()))
                .show_node(node.is_none())
                .source_node(node.clone().map(AttrValue::from))
                .on_sent(props.on_reload_click.clone())
                .on_task({
                    let link = ctx.link().clone();
                    move |upid: RemoteUpid| link.show_task_progress(upid.to_string())
                })
                .into(),
            ),
            ViewState::MigrateWindow(guest_info, source_node, name) => Some(
                MigrateWindow::new(props.remote.clone(), *guest_info, name.clone())
                    .source_node(AttrValue::from(source_node.clone()))
                    .on_close(ctx.link().change_view_callback(|_| None))
                    .on_submit({
                        let link = ctx.link().clone();
                        move |upid: RemoteUpid| link.show_task_progress(upid.to_string())
                    })
                    .into(),
            ),
            ViewState::RowMenu(id, position) => {
                let store = self.store.read();
                let node = store.lookup_node(&Key::from(id.as_str()))?;
                let PveTreeNode::Resource(resource) = node.record() else {
                    return None;
                };
                let link = ctx.link();
                let actions = tree_guest_actions(
                    link,
                    &self.acl_context,
                    &props.remote,
                    resource,
                    &props.pve_manager_versions,
                )?;
                let menu = actions.menu(true);
                let (x, y) = *position;
                let id = id.clone();
                Some(
                    menu.at_position(x, y)
                        .on_close(link.callback(move |_| Msg::CloseRowMenu(id.clone(), (x, y))))
                        .into(),
                )
            }
        }
    }

    fn load(
        &self,
        _ctx: &LoadableComponentContext<Self>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), anyhow::Error>>>> {
        Box::pin(async move { Ok(()) })
    }
}

fn create_empty_node(node_id: String) -> PveTreeNode {
    PveTreeNode::Resource(PveResource::Node(PveNodeResource {
        cgroup_mode: Default::default(),
        cpu: Default::default(),
        maxcpu: Default::default(),
        id: node_id,
        maxmem: Default::default(),
        mem: Default::default(),
        node: Default::default(),
        uptime: Default::default(),
        status: Default::default(),
        level: Default::default(),
        ha_state: Default::default(),
    }))
}

fn collect_scope_guests(node: &KeyedSlabTreeNodeRef<PveTreeNode>, remote: &str) -> Vec<GuestEntry> {
    let mut guests = Vec::new();
    node.visit_children(&mut |child| {
        if let PveTreeNode::Resource(res @ (PveResource::Qemu(_) | PveResource::Lxc(_))) =
            child.record()
        {
            let resource = match res {
                PveResource::Qemu(q) => Resource::PveQemu(q.clone()),
                PveResource::Lxc(c) => Resource::PveLxc(c.clone()),
                _ => return,
            };
            guests.push(GuestEntry {
                remote: remote.to_string(),
                resource,
            });
        }
    });
    guests
}

fn bulk_actions_button(
    link: LoadableComponentScope<PveTreeComp>,
    node: Option<String>,
    acl: &AclContext,
    guests: &[GuestEntry],
    migrate_extra: Option<&str>,
    offline: bool,
) -> Html {
    let label = tr!("Bulk Actions");
    let button = MenuButton::new("")
        .class("pwt-button-text")
        .icon_class("fa fa-fw fa-ellipsis-v")
        .aria_label(label.clone())
        .tabindex(-1)
        .disabled(offline)
        .menu(bulk_guest_action_menu(
            move |action| link.send_message(Msg::Bulk(action, node.clone())),
            |action| bulk_action_disabled_reason(acl, guests, action, migrate_extra),
        ));
    // like for the shutdown menu, a tooltip would cover the opened menu
    if offline {
        Tooltip::new(button)
            .rich_tip(lines([label, tr!("The node is offline")]))
            .into()
    } else {
        button.attribute("title", label).into()
    }
}

fn columns(
    link: LoadableComponentScope<PveTreeComp>,
    store: TreeStore<PveTreeNode>,
    remote: String,
    querying: bool,
    has_multiple_nodes: bool,
    acl: AclContext,
    pve_manager_versions: Rc<BTreeMap<String, Version>>,
) -> Rc<Vec<DataTableHeader<PveTreeNode>>> {
    let migrate_disabled =
        (!has_multiple_nodes).then(|| tr!("Migration requires at least two nodes"));
    let action_store = store.clone();
    Rc::new(vec![
        DataTableColumn::new("Type/ID")
            .flex(1)
            .tree_column(store)
            .render(move |entry: &PveTreeNode| {
                let mut extra = None;
                let (icon, text) = match entry {
                    PveTreeNode::Root if querying => (
                        Container::from_tag("i").class("pwt-loading-icon"),
                        tr!("Querying Remote..."),
                    ),
                    PveTreeNode::Root => (
                        Container::new().with_child(Fa::new("server")),
                        tr!("Datacenter"),
                    ),
                    PveTreeNode::Resource(r) => {
                        extra = render_resource_extra_info(r);
                        (render_status_icon(r), render_resource_name(r, true))
                    }
                };

                render_tree_column(icon.into(), text)
                    .with_optional_child(extra)
                    .into()
            })
            .into(),
        DataTableColumn::new(tr!("Actions"))
            .width("118px")
            .render(move |entry: &PveTreeNode| {
                let (node, local_id) = match entry {
                    PveTreeNode::Root => (None, "root".to_string()),
                    PveTreeNode::Resource(resource) => {
                        if let Some(actions) = tree_guest_actions(
                            &link,
                            &acl,
                            &remote,
                            resource,
                            &pve_manager_versions,
                        ) {
                            return actions.controls();
                        }
                        let view = resource.as_resource_view();
                        (view.node().map(str::to_string), view.id())
                    }
                };
                let open_pve_ui = Tooltip::new(
                    ActionIcon::new("fa fa-external-link")
                        .aria_label(tr!("Open in PVE UI"))
                        .on_activate(open_pve_ui(&link, &remote, node, local_id)),
                )
                .tip(tr!("Open in PVE UI"));
                let open_shell = match entry {
                    // a placeholder for a node that the remote did not list has no name
                    PveTreeNode::Resource(PveResource::Node(node)) if !node.node.is_empty() => {
                        let version = pve_manager_versions.get(&node.node);
                        open_shell_action(&acl, &remote, &node.node, version)
                    }
                    _ => None,
                };

                Row::new()
                    .class(JustifyContent::FlexEnd)
                    // in front, so that the other icons stay in line with those of the other rows
                    .with_optional_child(open_shell)
                    .with_child(open_pve_ui)
                    .with_optional_child(match entry {
                        PveTreeNode::Root if !querying => {
                            let guests = {
                                let tree = action_store.read();
                                tree.root()
                                    .map(|root| collect_scope_guests(&root, &remote))
                                    .unwrap_or_default()
                            };
                            Some(bulk_actions_button(
                                link.clone(),
                                None,
                                &acl,
                                &guests,
                                migrate_disabled.as_deref(),
                                false,
                            ))
                        }
                        // a placeholder for a node that the remote did not list has no name
                        PveTreeNode::Resource(PveResource::Node(node)) if !node.node.is_empty() => {
                            // a node without status data yet is reported as unknown
                            let offline = !matches!(node.status.as_str(), "online" | "unknown");
                            let guests = if offline {
                                Vec::new()
                            } else {
                                let key = entry.extract_key();
                                let tree = action_store.read();
                                tree.lookup_node(&key)
                                    .map(|node_ref| collect_scope_guests(&node_ref, &remote))
                                    .unwrap_or_default()
                            };
                            Some(bulk_actions_button(
                                link.clone(),
                                Some(node.node.clone()),
                                &acl,
                                &guests,
                                migrate_disabled.as_deref(),
                                offline,
                            ))
                        }
                        _ => None,
                    })
                    .into()
            })
            .into(),
    ])
}

/// The row action that opens a shell on `node` in its own window, if the user has `Sys.Console`
/// and the pve-manager version of the node is new enough.
fn open_shell_action(
    acl: &AclContext,
    remote: &str,
    node: &str,
    pve_manager_version: Option<&Version>,
) -> Option<Tooltip> {
    let may_open = acl.check_privs(&["resource", remote, "node", node], PRIV_SYS_CONSOLE);
    let blocked = utils::console_unavailable_reason(may_open, pve_manager_version, node);
    blocked.is_none().then(|| {
        let (remote, node) = (remote.to_string(), node.to_string());
        action_tooltip(
            ActionIcon::new("fa fa-terminal")
                .on_activate(move |_| utils::open_node_shell(&remote, &node)),
            tr!("Open Shell"),
            None,
        )
    })
}

/// A callback that opens the resource in the web interface of the remote, in a new tab. It also
/// closes the menu of a right click on a guest, which the other actions replace with a dialog.
fn open_pve_ui<IN>(
    link: &LoadableComponentScope<PveTreeComp>,
    remote: &str,
    node: Option<String>,
    local_id: String,
) -> Callback<IN> {
    let link = link.clone();
    let remote = remote.to_string();
    Callback::from(move |_| {
        link.change_view(None);
        // there must be a remote with a connections config if were already here
        if let Some(url) = get_deep_url(&link, &remote, node.as_deref(), &local_id) {
            let _ = window().open_with_url(&url.href());
        }
    })
}

/// Builds the row actions for a guest resource, or `None` for non-guest resources.
fn tree_guest_actions<'a>(
    link: &LoadableComponentScope<PveTreeComp>,
    acl: &AclContext,
    remote: &str,
    resource: &'a PveResource,
    pve_manager_versions: &BTreeMap<String, Version>,
) -> Option<GuestRowActions<'a>> {
    let guest = resource.as_resource_view();
    let guest_info = GuestInfo::new(guest.guest_type()?.into(), guest.vmid()?);
    let node = guest.node().map(str::to_string);
    let name = guest.name().to_string();
    let id = guest.global_id().to_string();
    let on_power = {
        let link = link.clone();
        Callback::from(move |action| link.change_view(Some(ViewState::Confirm(action, id.clone()))))
    };
    let on_migrate = {
        let link = link.clone();
        let node = node.clone().unwrap_or_default();
        Callback::from(move |_| {
            let view = ViewState::MigrateWindow(guest_info, node.clone(), name.clone());
            link.change_view(Some(view))
        })
    };
    let pve_manager_version = node.as_deref().and_then(|n| pve_manager_versions.get(n));
    let on_console = {
        let link = link.clone();
        let remote = remote.to_string();
        let node = node.clone().unwrap_or_default();
        Callback::from(move |novnc| {
            link.change_view(None);
            utils::open_guest_console(&remote, &node, guest_info, novnc);
        })
    };
    let on_open_pve_ui = open_pve_ui(link, remote, node, guest_info.local_id());
    Some(
        GuestRowActions::new(
            guest,
            acl,
            remote,
            guest_info.vmid,
            on_power,
            on_migrate,
            on_open_pve_ui,
        )
        .with_console(pve_manager_version, on_console),
    )
}

#[cfg(test)]
mod tests {
    use super::{Key, route_key};

    #[test]
    fn route_key_maps_root_and_resources() {
        for root in ["", "_", "datacenter"] {
            assert_eq!(route_key("pdmtest", root), Key::from("__root__"), "{root}");
        }
        assert_eq!(
            route_key("pdmtest", "guest+200"),
            Key::from("remote/pdmtest/guest/200")
        );
        assert_eq!(
            route_key("pdmtest", "node+pdmtest1"),
            Key::from("remote/pdmtest/node/pdmtest1")
        );
        assert_eq!(
            route_key("pdmtest", "storage+pdmtest1+local"),
            Key::from("remote/pdmtest/storage/pdmtest1/local")
        );
    }
}
