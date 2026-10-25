use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use gloo_utils::window;
use yew::html::Scope;
use yew::virtual_dom::{Key, VComp, VNode};
use yew::{Component, Properties};

use pwt::css::{AlignItems, FlexFit, FontStyle};
use pwt::prelude::*;
use pwt::props::ExtractPrimaryKey;
use pwt::state::{KeyedSlabTree, NavigationContext, NavigationContextExt, Selection, TreeStore};
use pwt::widget::data_table::{DataTable, DataTableColumn, DataTableHeader};
use pwt::widget::form::Field;
use pwt::widget::{ActionIcon, Button, Column, Container, Fa, Row, Toolbar, Tooltip, Trigger};

use pbs_api_types::DataStoreConfig;
use pdm_api_types::resource::PbsDatastoreResource;

use crate::get_deep_url;
use crate::pbs::render_datastore_status_icon;
use crate::renderer::render_tree_column;

#[derive(Clone, PartialEq)]
pub enum PbsTreeNode {
    Root,
    /// A datastore identified by name.
    Datastore(String),
}

impl ExtractPrimaryKey for PbsTreeNode {
    fn extract_key(&self) -> yew::virtual_dom::Key {
        match self {
            PbsTreeNode::Root => Key::from("__root__"),
            PbsTreeNode::Datastore(name) => Key::from(name.as_str()),
        }
    }
}

#[derive(PartialEq, Properties)]
pub struct PbsTree {
    remote: String,
    resources: Rc<Vec<DataStoreConfig>>,
    datastore_resources: Rc<HashMap<String, PbsDatastoreResource>>,
    loading: bool,
    on_select: Callback<PbsTreeNode>,
    on_reload_click: Callback<()>,
}

impl PbsTree {
    pub fn new(
        remote: String,
        resources: Rc<Vec<DataStoreConfig>>,
        datastore_resources: Rc<HashMap<String, PbsDatastoreResource>>,
        loading: bool,
        on_select: impl Into<Callback<PbsTreeNode>>,
        on_reload_click: impl Into<Callback<()>>,
    ) -> Self {
        Self {
            remote,
            resources,
            datastore_resources,
            loading,
            on_select: on_select.into(),
            on_reload_click: on_reload_click.into(),
        }
    }
    /// Returns whether a load of the remote finished with the change from `old`, whatever it
    /// brought: datastores, none, or an error.
    fn finishes_load(&self, old: &Self) -> bool {
        old.loading && !self.loading
    }
}

impl From<PbsTree> for VNode {
    fn from(val: PbsTree) -> Self {
        VComp::new::<PbsTreeComp>(Rc::new(val), None).into()
    }
}

pub enum Msg {
    Filter(String),
    KeySelected(Option<Key>),
    RouteChanged(String),
}

fn route_key(path: &str) -> Key {
    if path == "_" || path.is_empty() {
        Key::from("__root__")
    } else {
        Key::from(path)
    }
}

fn route_matches_current(current: &str, route: &str) -> bool {
    if route.is_empty() {
        current.is_empty() || current == "_"
    } else {
        current == route
    }
}

#[doc(hidden)]
pub struct PbsTreeComp {
    columns: Rc<Vec<DataTableHeader<PbsTreeNode>>>,
    filter: String,
    store: TreeStore<PbsTreeNode>,
    view_selection: Selection,
    pending_key: Option<Key>,
    loaded: bool,
    /// Whether a load of the remote finished, before which the root says that it is queried.
    queried: bool,
    _nav_handle: ContextHandle<NavigationContext>,
}

impl PbsTreeComp {
    fn load_tree(&mut self, ctx: &yew::Context<Self>) {
        let mut tree = KeyedSlabTree::new();
        let mut root = tree.set_root(PbsTreeNode::Root);

        let props = ctx.props();
        for datastore in props.resources.iter() {
            root.append(PbsTreeNode::Datastore(datastore.name.clone()));
        }

        root.set_expanded(true);
        root.sort_by(true, |a, b| match (a, b) {
            (PbsTreeNode::Root, PbsTreeNode::Root) => Ordering::Equal,
            (PbsTreeNode::Root, _) => Ordering::Less,
            (_, PbsTreeNode::Root) => Ordering::Greater,
            (PbsTreeNode::Datastore(a), PbsTreeNode::Datastore(b)) => a.cmp(b),
        });

        self.store.write().update_root_tree(tree);
        if !self.loaded {
            self.loaded = true;
            let select_key = self
                .pending_key
                .take()
                .or_else(|| self.view_selection.selected_key())
                .unwrap_or_else(|| Key::from("__root__"));
            let record = self
                .store
                .read()
                .lookup_node(&select_key)
                .map(|node| node.record().clone());
            if let Some(record) = record {
                self.view_selection.select(select_key);
                ctx.props().on_select.emit(record);
            } else {
                self.view_selection.select(Key::from("__root__"));
            }
        }
    }
}

impl Component for PbsTreeComp {
    type Message = Msg;
    type Properties = PbsTree;

    fn create(ctx: &yew::Context<Self>) -> Self {
        let mut tree = KeyedSlabTree::new();
        tree.set_root(PbsTreeNode::Root);
        let store = TreeStore::new();
        store.write().update_root_tree(tree);

        let props = ctx.props();
        let view_selection = Selection::new().on_select(
            ctx.link()
                .callback(|selection: Selection| Msg::KeySelected(selection.selected_key())),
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

        let pending_key = Some(route_key(&_nav_ctx.path()));
        Self {
            columns: columns(
                ctx.link().clone(),
                store.clone(),
                props.remote.clone(),
                true,
                props.datastore_resources.clone(),
            ),
            filter: String::new(),
            store,
            view_selection,
            pending_key,
            loaded: false,
            queried: false,
            _nav_handle,
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::Filter(filter) => {
                let changed = self.filter != filter;
                self.filter = filter;
                if self.filter.is_empty() {
                    self.store.set_filter(None);
                } else {
                    let text = self.filter.to_lowercase();
                    self.store
                        .set_filter(move |entry: &PbsTreeNode| match entry {
                            PbsTreeNode::Root => true,
                            PbsTreeNode::Datastore(name) => name.to_lowercase().contains(&text),
                        });
                }
                changed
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
                    let route = match &record {
                        PbsTreeNode::Root => String::new(),
                        PbsTreeNode::Datastore(name) => name.clone(),
                    };
                    if let Some(nav) = ctx.link().nav_context() {
                        if !route_matches_current(&nav.path(), &route) {
                            ctx.link().push_relative_route(&route);
                        }
                    }
                    ctx.props().on_select.emit(record);
                }
                true
            }
            Msg::RouteChanged(path) => {
                let key = route_key(&path);
                if self.loaded {
                    self.view_selection.select(key);
                } else {
                    self.pending_key = Some(key);
                }
                true
            }
        }
    }

    fn changed(&mut self, ctx: &Context<Self>, old_props: &Self::Properties) -> bool {
        let props = ctx.props();
        if props.resources != old_props.resources {
            self.load_tree(ctx);
        }
        let finished = !self.queried && props.finishes_load(old_props);
        if finished {
            self.queried = true;
        }
        if finished || props.datastore_resources != old_props.datastore_resources {
            self.columns = columns(
                ctx.link().clone(),
                self.store.clone(),
                props.remote.clone(),
                !self.queried,
                props.datastore_resources.clone(),
            );
        }
        true
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let link = ctx.link();

        let nav = DataTable::new(Rc::clone(&self.columns), self.store.clone())
            .selection(self.view_selection.clone())
            .striped(false)
            .borderless(true)
            .hover(true)
            .class(FlexFit)
            .show_header(false);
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
                            .with_child(Fa::new("database"))
                            .with_child(tr!("Datastores")),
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
}

fn columns(
    link: Scope<PbsTreeComp>,
    store: TreeStore<PbsTreeNode>,
    remote: String,
    querying: bool,
    datastore_resources: Rc<HashMap<String, PbsDatastoreResource>>,
) -> Rc<Vec<DataTableHeader<PbsTreeNode>>> {
    let remote_name = remote.clone();
    let tree_column = DataTableColumn::new("Type/ID")
        .flex(1)
        .tree_column(store)
        .render(move |entry: &PbsTreeNode| {
            let (icon, text) = match entry {
                PbsTreeNode::Root if querying => (
                    Container::from_tag("i").class("pwt-loading-icon"),
                    tr!("Querying Remote..."),
                ),
                PbsTreeNode::Root => (
                    Container::new().with_child(Fa::new("building-o")),
                    // TODO: get real node hostname from PBS API.
                    remote_name.clone(),
                ),
                PbsTreeNode::Datastore(name) => {
                    let status = datastore_resources
                        .get(name)
                        .map(PbsDatastoreResource::status);
                    (
                        render_datastore_status_icon("database", status),
                        name.clone(),
                    )
                }
            };
            render_tree_column(icon.into(), text).into()
        })
        .into();

    let link_column = DataTableColumn::new("link")
        .render(move |entry: &PbsTreeNode| {
            let local_id = match entry {
                PbsTreeNode::Root => String::new(),
                PbsTreeNode::Datastore(name) => name.clone(),
            };
            Tooltip::new(ActionIcon::new("fa fa-external-link").on_activate({
                let link = link.clone();
                let remote = remote.clone();
                move |_| {
                    // there must be a remote with a connections config if were already here
                    if let Some(url) = get_deep_url(&link, &remote, None, &local_id) {
                        let _ = window().open_with_url(&url.href());
                    }
                }
            }))
            .tip(tr!("Open in PBS UI"))
            .into()
        })
        .into();

    Rc::new(vec![tree_column, link_column])
}
#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::rc::Rc;

    use super::{Key, PbsTree, PbsTreeNode, route_key, route_matches_current};

    #[test]
    fn route_key_maps_root_and_datastores() {
        assert_eq!(route_key(""), Key::from("__root__"));
        assert_eq!(route_key("_"), Key::from("__root__"));
        assert_eq!(route_key("pdmtest-store"), Key::from("pdmtest-store"));
    }

    #[test]
    fn route_matches_current_handles_empty_root_segment() {
        assert!(route_matches_current("", ""));
        assert!(route_matches_current("_", ""));
        assert!(!route_matches_current("pdmtest-store", ""));
        assert!(route_matches_current("pdmtest-store", "pdmtest-store"));
        assert!(!route_matches_current("_", "pdmtest-store"));
    }

    #[test]
    fn a_load_finishes_also_without_datastores() {
        let tree = |loading| {
            PbsTree::new(
                "remote".into(),
                Rc::new(Vec::new()),
                Rc::new(HashMap::new()),
                loading,
                |_: PbsTreeNode| {},
                |_: ()| {},
            )
        };
        assert!(tree(false).finishes_load(&tree(true)));
        assert!(!tree(true).finishes_load(&tree(false)));
        assert!(!tree(false).finishes_load(&tree(false)));
    }
}
