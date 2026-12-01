use std::{cmp::Ordering, rc::Rc};

use anyhow::Error;
use gloo_timers::callback::Timeout;
use serde_json::json;
use web_sys::window;
use yew::{
    Component,
    html::{IntoEventCallback, IntoPropValue},
    virtual_dom::Key,
};

use pwt::{
    AsyncPool,
    css::{FlexFit, FontColor},
    prelude::*,
    props::ExtractPrimaryKey,
    state::{Selection, TreeStore},
    widget::{
        ActionIcon, Column, Container, Fa, Panel, Progress, Row, Tooltip,
        data_table::{
            DataTable, DataTableCellRenderArgs, DataTableColumn, DataTableHeader,
            DataTableKeyboardEvent, DataTableMouseEvent,
        },
    },
};
use pwt_macros::{builder, widget};

use proxmox_yew_comp::{Status, http_get};

use pdm_api_types::resource::{AsResourceView, RemoteResources, Resource};

use crate::{
    RemoteList,
    dashboard::view::ViewContext,
    get_deep_url,
    renderer::{remote_icon, render_resource_extra_info, render_resource_name, render_status_icon},
};

const REFRESH_TIME_S: u32 = 60;
const INPUT_BUFFER_MS: u32 = 500;

/// A simple counter that, when used as a property, can be used to force refresh a child component.
#[derive(Clone, PartialEq)]
pub struct RedrawController(pub usize);

impl RedrawController {
    /// increase the counter, triggering a property change
    ///
    /// After this, the child component has to be rerendered in the `view` method with a new clone
    /// of this controller.
    pub fn redraw_request(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }

    /// Returns a new RedrawController
    pub fn new() -> Self {
        Self(0)
    }
}

#[widget(comp=PdmResourceTree, @element)]
#[derive(Properties, Clone, PartialEq)]
#[builder]
/// A grid with a tree representation of all available resources (Remotes, Nodes, Guests,..)
pub struct ResourceTree {
    #[prop_or_default]
    #[builder]
    /// If given, passing the term to the backend where the filtering happens before the load
    pub search_term: String,

    #[prop_or_default]
    #[builder]
    /// If this is true, we wait with the load until we have a search term
    pub search_only: bool,

    #[prop_or_default]
    #[builder_cb(IntoEventCallback, into_event_callback, ())]
    /// Triggered after the user navigated to an entry by clicking or using the keyboard
    pub on_navigate: Option<Callback<()>>,

    #[prop_or_default]
    #[builder(IntoPropValue, into_prop_value)]
    /// If set, will trigger a reload on a redraw request.
    pub redraw_controller: Option<RedrawController>,
}

impl ResourceTree {
    pub fn new() -> Self {
        yew::props!(Self {})
    }
}

impl Default for ResourceTree {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, PartialEq)]
enum PdmTreeEntry {
    Root,
    Resource(String, Resource),
    /// A remote with its icon and the error of querying it.
    Remote(String, &'static str, Option<String>),
}

impl ExtractPrimaryKey for PdmTreeEntry {
    fn extract_key(&self) -> Key {
        match self {
            PdmTreeEntry::Root => Key::from("__root__"),
            PdmTreeEntry::Resource(_, resource) => Key::from(resource.global_id()),
            PdmTreeEntry::Remote(remote, ..) => Key::from(remote.as_str()),
        }
    }
}

async fn load_resources(
    search_term: String,
    view: Option<AttrValue>,
) -> Result<Vec<RemoteResources>, Error> {
    let mut params = json!({ "max-age": REFRESH_TIME_S });
    if !search_term.is_empty() {
        params["search"] = search_term.into();
    }
    if let Some(view) = view {
        params["view"] = view.to_string().into();
    }
    http_get("/resources/list", Some(params)).await
}

pub enum Msg {
    Load,
    LoadResult(Result<Vec<RemoteResources>, Error>),
    RemoteListChanged(RemoteList),
    NavigateToEntry(Key),
}

pub struct PdmResourceTree {
    last_error: Option<Error>,
    loading: bool,
    store: TreeStore<PdmTreeEntry>,
    remote_list: RemoteList,
    _context_listener: ContextHandle<RemoteList>,
    selection: Selection,
    _load_timeout: Option<Timeout>,
    async_pool: AsyncPool,
}

impl PdmResourceTree {}

impl Component for PdmResourceTree {
    type Message = Msg;
    type Properties = ResourceTree;

    fn create(ctx: &yew::Context<Self>) -> Self {
        let props = ctx.props();
        let (list, _context_listener) = ctx
            .link()
            .context(ctx.link().callback(Msg::RemoteListChanged))
            .expect("No Remote list context provided");

        if !props.search_only || !props.search_term.is_empty() {
            ctx.link().clone().send_message(Msg::Load);
        }

        let store = TreeStore::new().view_root(false);
        let selection = Selection::new();

        Self {
            loading: false,
            last_error: None,
            store,
            remote_list: list,
            _context_listener,
            selection,
            _load_timeout: None,
            async_pool: AsyncPool::new(),
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::Load => {
                let props = ctx.props();
                let link = ctx.link().clone();
                let search_term = props.search_term.clone();

                let view = ctx
                    .link()
                    .context::<ViewContext>(Callback::from(|_| {}))
                    .and_then(|(context, _)| context.name);

                if !props.search_only || !search_term.is_empty() {
                    // a load still running is for a previous search or remote list, abort it
                    self.async_pool = AsyncPool::new();
                    let async_pool = self.async_pool.clone();
                    self._load_timeout = Some(Timeout::new(INPUT_BUFFER_MS, move || {
                        async_pool.send_future(link, async move {
                            Msg::LoadResult(load_resources(search_term, view).await)
                        });
                    }));
                    self.loading = true;
                }
                true
            }
            Msg::LoadResult(res) => {
                match res {
                    Ok(result) => {
                        self.last_error = None;
                        let mut store = self.store.write();
                        let mut root = store.set_root(PdmTreeEntry::Root);
                        for res in result.into_iter() {
                            // search results do not list all nodes, so use the remote list
                            let icon = self
                                .remote_list
                                .iter()
                                .find(|remote| remote.id == res.remote)
                                .map_or("server", |remote| {
                                    remote_icon(remote.ty, crate::is_cluster(remote))
                                });
                            let mut node = root.append(PdmTreeEntry::Remote(
                                res.remote.clone(),
                                icon,
                                res.error,
                            ));
                            node.set_expanded(true);
                            for entry in res.resources.into_iter() {
                                if let Resource::PbsNode(_) = entry {
                                    continue;
                                }

                                node.append(PdmTreeEntry::Resource(res.remote.clone(), entry));
                            }
                        }
                        store.sort_by(true, |a, b| match (a, b) {
                            (PdmTreeEntry::Root, PdmTreeEntry::Root) => Ordering::Equal,
                            (PdmTreeEntry::Root, _) => Ordering::Less,
                            (_, PdmTreeEntry::Root) => Ordering::Greater,
                            (PdmTreeEntry::Remote(a, ..), PdmTreeEntry::Remote(b, ..)) => a.cmp(b),
                            (PdmTreeEntry::Remote(..), _) => Ordering::Less,
                            (_, PdmTreeEntry::Remote(..)) => Ordering::Greater,
                            (PdmTreeEntry::Resource(_, a), PdmTreeEntry::Resource(_, b)) => {
                                a.id().cmp(&b.id())
                            }
                        });
                    }
                    Err(err) => self.last_error = Some(err),
                }
                self.loading = false;
                true
            }
            Msg::RemoteListChanged(list) => {
                let reload = self.remote_list.len() != list.len();
                self.remote_list = list;
                if reload && !self.remote_list.is_empty() {
                    ctx.link().send_message(Msg::Load);
                }
                true
            }
            Msg::NavigateToEntry(key) => {
                let store = self.store.read();
                let root = store.root().unwrap();

                let mut navigated = false;
                if let Some(node) = root.find_node_by_key(&key) {
                    match node.record() {
                        PdmTreeEntry::Root => {}
                        PdmTreeEntry::Resource(remote, resource) => {
                            crate::navigate_to(ctx.link(), remote, Some(resource));
                            navigated = true;
                        }
                        PdmTreeEntry::Remote(remote, ..) => {
                            crate::navigate_to(ctx.link(), remote, None);
                            navigated = true;
                        }
                    }
                }

                if navigated {
                    if let Some(cb) = &ctx.props().on_navigate {
                        cb.emit(());
                    }
                }
                false
            }
        }
    }

    fn changed(&mut self, ctx: &Context<Self>, old_props: &Self::Properties) -> bool {
        let props = ctx.props();

        let needs_reload = props.search_term != old_props.search_term;
        let mut redraw_request = false;
        if let Some(redraw_controller) = props.redraw_controller.clone() {
            redraw_request = match &old_props.redraw_controller {
                Some(controller) => controller.0 != redraw_controller.0,
                None => true,
            };
        }
        // A refresh of the same search waits for a running load instead of replacing it, so that a
        // slow load cannot be restarted forever.
        let refresh = redraw_request && !self.loading;
        if needs_reload || refresh {
            if !props.search_only || !props.search_term.is_empty() {
                ctx.link().clone().send_message(Msg::Load);
            } else if props.search_term.is_empty() {
                // clear grid, and drop pending or running loads that could fill it again
                self._load_timeout = None;
                self.async_pool = AsyncPool::new();
                ctx.link()
                    .clone()
                    .send_message(Msg::LoadResult(Ok(Vec::new())));
            }
        }

        true
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();
        let table = DataTable::new(columns(ctx.link(), self.store.clone()), self.store.clone())
            .selection(self.selection.clone())
            .on_row_click({
                let link = ctx.link().clone();
                move |event: &mut DataTableMouseEvent| {
                    link.send_message(Msg::NavigateToEntry(event.record_key.clone()));
                }
            })
            .on_row_keydown({
                let link = ctx.link().clone();
                move |event: &mut DataTableKeyboardEvent| {
                    if let "Enter" | " " = event.key().as_str() {
                        link.send_message(Msg::NavigateToEntry(event.record_key.clone()))
                    }
                }
            })
            .class(FlexFit)
            .hover(true)
            .borderless(true);

        let has_data = self
            .store
            .read()
            .root()
            .map(|root| root.children_count() > 0)
            .unwrap_or_default();

        Panel::new()
            .with_std_props(&props.std_props)
            .listeners(&props.listeners)
            .with_child(
                Column::new()
                    .class(FlexFit)
                    // FIXME: use streaming with some kind of indicator instead of a loadmask
                    .with_child(table)
                    .with_optional_child(self.loading.then_some(Progress::new()))
                    .with_optional_child(
                        (!has_data && !self.loading).then_some(
                            Row::new()
                                .padding(4)
                                .gap(2)
                                .with_child(Fa::new("search").class(FontColor::NeutralAlt).large())
                                .with_child(tr!("No data")),
                        ),
                    )
                    .with_optional_child(self.last_error.as_ref().map(|err| {
                        Row::new()
                            .border_top(true)
                            .padding(4)
                            .gap(2)
                            .with_child(Fa::from(Status::Error).large())
                            .with_child(crate::error_text(err))
                    })),
            )
            .into()
    }
}

fn columns(
    link: &html::Scope<PdmResourceTree>,
    store: TreeStore<PdmTreeEntry>,
) -> Rc<Vec<DataTableHeader<PdmTreeEntry>>> {
    Rc::new(vec![
        DataTableColumn::new(tr!("ID"))
            .tree_column(store)
            .flex(1)
            .render_cell(|args: &mut DataTableCellRenderArgs<PdmTreeEntry>| {
                let item = args.record();
                let mut colspan = false;
                let (icon, text, tooltip) = match &item {
                    PdmTreeEntry::Root => (
                        Container::new().with_child(Fa::new("server").fixed_width()),
                        html! {{"root"}},
                        None,
                    ),
                    PdmTreeEntry::Resource(_, resource) => (
                        render_status_icon(resource),
                        Row::new()
                            .gap(1)
                            .with_child(render_resource_name(resource, true))
                            .with_optional_child(render_resource_extra_info(resource))
                            .into(),
                        None,
                    ),
                    PdmTreeEntry::Remote(remote, icon, err) => (
                        Container::new()
                            .class("pdm-type-icon")
                            .with_child(Fa::new(*icon).fixed_width())
                            .with_optional_child(err.is_some().then_some(
                                Fa::from(Status::Error).fixed_width().class("status-icon"),
                            )),
                        match err {
                            Some(err) => {
                                colspan = true;
                                format!("{remote} - {err}").into()
                            }
                            None => remote.into(),
                        },
                        err.as_ref().map(|err| err.to_string()),
                    ),
                };
                if colspan {
                    args.set_attribute("colspan", "2");
                }
                Tooltip::new(Row::new().gap(4).with_child(icon).with_child(text))
                    .tip(tooltip)
                    .into()
            })
            .into(),
        DataTableColumn::new(tr!("Node"))
            .width("150px")
            .render(|item: &PdmTreeEntry| {
                match item {
                    PdmTreeEntry::Root => "",
                    PdmTreeEntry::Resource(_, resource) => {
                        resource.as_resource_view().node().unwrap_or("")
                    }
                    PdmTreeEntry::Remote(..) => "",
                }
                .into()
            })
            .into(),
        DataTableColumn::new(tr!("UI"))
            .width("50px")
            .justify("right")
            .render({
                let link = link.clone();
                move |item: &PdmTreeEntry| {
                    let (remote, id, node) = match item {
                        PdmTreeEntry::Root => return html! {},
                        PdmTreeEntry::Resource(remote_id, resource) => {
                            (remote_id, resource.id(), resource.as_resource_view().node())
                        }
                        PdmTreeEntry::Remote(remote_id, ..) => (remote_id, String::new(), None),
                    };

                    match get_deep_url(&link, remote, node, &id) {
                        Some(url) => ActionIcon::new("fa fa-external-link")
                            .on_activate(move |_| {
                                let _ = window().unwrap().open_with_url(&url.href());
                            })
                            .into(),
                        None => html! {},
                    }
                }
            })
            .into(),
    ])
}
