use std::collections::HashMap;
use std::rc::Rc;

use anyhow::Error;
use futures::join;
use js_sys::Date;
use serde_json::{Value, json};
use yew::virtual_dom::{VComp, VNode};

use proxmox_yew_comp::percent_encoding::percent_encode_component;
use proxmox_yew_comp::{AclContext, Status, http_get, http_put};
use pwt::css;
use pwt::prelude::*;
use pwt::props::StorageLocation;
use pwt::state::{PersistentState, SharedState, SharedStateObserver};
use pwt::widget::container::span;
use pwt::widget::{Button, Fa, Panel, Row};
use pwt::widget::{Column, Container, Progress, error_message, form::FormContext};
use pwt::{AsyncAbortGuard, AsyncPool};

use crate::dashboard::refresh_config_edit::{
    DEFAULT_MAX_AGE_S, DEFAULT_REFRESH_INTERVAL_S, FORCE_RELOAD_MAX_AGE_S, INITIAL_MAX_AGE_S,
    RefreshConfig, refresh_config_id,
};
use crate::dashboard::subscription_info::create_subscriptions_dialog;
use crate::dashboard::tasks::get_task_options;
use crate::dashboard::{
    DashboardStatusRow, create_gauge_panel, create_guest_panel, create_map_panel,
    create_node_panel, create_pbs_datastores_panel, create_refresh_config_edit_window,
    create_remote_panel, create_resource_tree, create_sdn_panel, create_subscription_panel,
    create_task_summary_panel, create_top_entities_panel,
};
use crate::remotes::AddWizard;
use crate::renderer::empty_state;
use crate::widget::RedrawController;
use crate::{LoadResult, RemoteList, pdm_client};

use pdm_api_types::remotes::RemoteType;
use pdm_api_types::resource::ResourcesStatus;
use pdm_api_types::subscription::RemoteSubscriptions;
use pdm_api_types::views::{
    RowWidget, TaskSummaryGrouping, ViewConfig, ViewLayout, ViewTemplate, WidgetType,
};
use pdm_api_types::{CachedLocationInfo, PRIV_RESOURCE_MODIFY, TaskStatistics};
use pdm_client::types::TopEntities;
use pdm_search::{Search, SearchTerm};

mod row_view;
pub use row_view::RowView;

mod row_element;

#[derive(Debug, Clone, PartialEq, Copy)]
pub enum EditingMessage {
    Start,
    Cancel,
    Finish,
}

#[derive(Properties, PartialEq)]
pub struct View {
    view: Option<AttrValue>,
}

impl From<View> for VNode {
    fn from(val: View) -> Self {
        let comp = VComp::new::<ViewComp>(Rc::new(val), None);
        VNode::from(comp)
    }
}

impl View {
    pub fn new(view: impl Into<Option<AttrValue>>) -> Self {
        Self { view: view.into() }
    }
}

#[derive(PartialEq, Clone)]
/// Used to provide the current view name via a [`ContextProvider`]
pub struct ViewContext {
    pub name: Option<AttrValue>,
}

pub enum LoadingResult {
    Resources(Result<ResourcesStatus, Error>),
    TopEntities(Result<pdm_client::types::TopEntities, proxmox_client::Error>),
    TaskStatistics(Result<TaskStatistics, Error>),
    SubscriptionInfo(Result<Vec<RemoteSubscriptions>, Error>),
    Locations(Result<HashMap<String, CachedLocationInfo>, Error>),
    All,
}

pub enum Msg {
    ViewTemplateLoaded(Result<ViewTemplate, Error>),
    LoadingResult(LoadingResult),
    CreateWizard(Option<RemoteType>),
    Reload(bool),       // force
    ConfigWindow(bool), // show
    UpdateConfig(RefreshConfig),
    ShowSubscriptionsDialog(bool),
    LayoutUpdate(ViewLayout),
    UpdateResult(Result<(), Error>),
    ForceSubscriptionUpdate,
    RemoteListUpdate(RemoteList),
    EditingState(Vec<EditingMessage>),
    UpdateAcl(AclContext),
}

struct ViewComp {
    template: LoadResult<ViewTemplate, Error>,

    render_args: WidgetRenderArgs,
    refresh_config: PersistentState<RefreshConfig>,

    async_pool: AsyncPool,
    // replaced by every refresh to abort the running one, so stale data cannot overwrite newer data
    load_guard: Option<AsyncAbortGuard>,
    loading: bool,
    load_finished_time: Option<f64>,
    show_config_window: bool,
    show_create_wizard: Option<RemoteType>,
    subscriptions_dialog: bool,

    remote_list: Option<RemoteList>,
    _remote_list_handle: Option<ContextHandle<RemoteList>>,

    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,

    editing_state: SharedState<Vec<EditingMessage>>,
    _editing_observer: SharedStateObserver<Vec<EditingMessage>>,
    update_result: LoadResult<(), Error>,
}

#[derive(Clone)]
struct WidgetRenderArgs {
    status: SharedState<LoadResult<ResourcesStatus, Error>>,
    subscriptions: SharedState<LoadResult<Vec<RemoteSubscriptions>, Error>>,
    top_entities: SharedState<LoadResult<TopEntities, proxmox_client::Error>>,
    statistics: SharedState<LoadResult<TaskStatistics, Error>>,
    locations: SharedState<LoadResult<HashMap<String, CachedLocationInfo>, Error>>,
    redraw_controller: RedrawController,
}

fn render_widget(
    link: yew::html::Scope<ViewComp>,
    item: &RowWidget,
    render_args: WidgetRenderArgs,
    refresh_config: RefreshConfig,
) -> Html {
    let WidgetRenderArgs {
        status,
        subscriptions,
        top_entities,
        statistics,
        locations,
        redraw_controller,
    } = render_args;

    let mut widget = match &item.r#type {
        WidgetType::Nodes { remote_type } => create_node_panel(*remote_type, status),
        WidgetType::Guests { guest_type } => {
            create_guest_panel(guest_type.map(|g| g.into()), status)
        }
        WidgetType::Remotes { show_wizard } => create_remote_panel(
            status,
            show_wizard.then_some(link.callback(|_| Msg::CreateWizard(Some(RemoteType::Pve)))),
            show_wizard.then_some(link.callback(|_| Msg::CreateWizard(Some(RemoteType::Pbs)))),
        ),
        WidgetType::PbsDatastores => create_pbs_datastores_panel(status),
        WidgetType::Subscription => create_subscription_panel(
            subscriptions.clone(),
            link.clone()
                .callback(move |_| Msg::ShowSubscriptionsDialog(true)),
        ),
        WidgetType::Sdn => create_sdn_panel(status),
        WidgetType::Leaderboard { leaderboard_type } => {
            create_top_entities_panel(top_entities, *leaderboard_type)
        }
        WidgetType::TaskSummary { grouping } => {
            let remotes = match grouping {
                TaskSummaryGrouping::Category => None,
                TaskSummaryGrouping::Remote => Some(5),
            };
            let (hours, since) = get_task_options(refresh_config.task_last_hours);
            create_task_summary_panel(statistics, remotes, hours, since)
        }
        WidgetType::ResourceTree => create_resource_tree(redraw_controller),
        WidgetType::NodeResourceGauge {
            resource,
            remote_type,
        } => create_gauge_panel(*resource, *remote_type, status),
        WidgetType::Map => create_map_panel(status, locations),
        WidgetType::UnknownWidget { widget_type, .. } => create_unknown_widget_panel(widget_type),
    };

    if let Some(title) = &item.title {
        widget.set_title(title.clone());
    }

    widget.border(false).class(css::FlexFit).into()
}

impl ViewComp {
    fn layout_shows_subscriptions(&self) -> bool {
        self.template
            .data
            .as_ref()
            .is_some_and(|data| required_api_calls(&data.layout).subscriptions)
    }

    fn reload(&mut self, ctx: &yew::Context<Self>) {
        let max_age = if self.load_finished_time.is_some() {
            self.refresh_config.max_age.unwrap_or(DEFAULT_MAX_AGE_S)
        } else {
            INITIAL_MAX_AGE_S
        };
        self.do_reload(ctx, max_age, false)
    }

    fn do_reload(&mut self, ctx: &yew::Context<Self>, max_age: u64, force_subscriptions: bool) {
        self.render_args.redraw_controller.redraw_request();
        if let Some(data) = self.template.data.as_ref() {
            let link = ctx.link().clone();
            let (_, since) = get_task_options(self.refresh_config.task_last_hours);
            let required = required_api_calls(&data.layout);

            self.loading = true;
            let view = ctx.props().view.clone();
            self.load_guard = Some(AsyncAbortGuard::spawn(async move {
                let add_view_filter = |params: &mut Value| {
                    if let Some(view) = &view {
                        params["view"] = view.to_string().into();
                    }
                };
                let status_future = async {
                    if required.status {
                        let mut params = json!({
                            "max-age": max_age,
                        });
                        add_view_filter(&mut params);
                        let res = http_get("/resources/status", Some(params)).await;
                        link.send_message(Msg::LoadingResult(LoadingResult::Resources(res)));
                    }
                };

                let entities_future = async {
                    if required.top_entities {
                        let client: pdm_client::PdmClient<Rc<proxmox_yew_comp::HttpClientWasm>> =
                            pdm_client();
                        let res = client
                            .get_top_entities(view.as_ref().map(|view| view.as_str()))
                            .await;
                        link.send_message(Msg::LoadingResult(LoadingResult::TopEntities(res)));
                    }
                };

                let tasks_future = async {
                    if required.task_statistics {
                        let mut params = json!({
                            "since": since,
                            "limit": 0,
                        });
                        add_view_filter(&mut params);
                        let res = http_get("/remotes/tasks/statistics", Some(params)).await;
                        link.send_message(Msg::LoadingResult(LoadingResult::TaskStatistics(res)));
                    }
                };

                let subs_future = async {
                    if required.subscriptions {
                        let res = load_subscriptions(view.as_deref(), force_subscriptions).await;
                        link.send_message(Msg::LoadingResult(LoadingResult::SubscriptionInfo(res)));
                    }
                };

                let location_future = async {
                    if required.locations {
                        let mut params = json!({});
                        // max-age for location has a sensible backend default and does not need to be
                        // updated as often, except if forced
                        if max_age <= FORCE_RELOAD_MAX_AGE_S {
                            params["max-age"] = max_age.into();
                        }
                        add_view_filter(&mut params);
                        let res = http_get("/resources/location-info", Some(params)).await;
                        link.send_message(Msg::LoadingResult(LoadingResult::Locations(res)));
                    }
                };

                join!(
                    status_future,
                    entities_future,
                    tasks_future,
                    subs_future,
                    location_future
                );
                link.send_message(Msg::LoadingResult(LoadingResult::All));
            }));
        } else {
            ctx.link()
                .send_message(Msg::LoadingResult(LoadingResult::All));
        }
    }
}

#[derive(Default)]
struct RequiredApiCalls {
    status: bool,
    top_entities: bool,
    task_statistics: bool,
    subscriptions: bool,
    locations: bool,
}

async fn load_subscriptions(
    view: Option<&str>,
    force: bool,
) -> Result<Vec<RemoteSubscriptions>, Error> {
    let mut params = json!({
        "verbose": true,
    });
    if force {
        params["max-age"] = 0.into();
    }
    if let Some(view) = view {
        params["view"] = view.into();
    }
    http_get("/resources/subscription", Some(params)).await
}

fn required_api_calls(layout: &ViewLayout) -> RequiredApiCalls {
    let mut api_calls = RequiredApiCalls::default();
    match layout {
        ViewLayout::Rows { rows } => {
            for row in rows {
                for item in row {
                    match item.r#type {
                        WidgetType::Nodes { .. }
                        | WidgetType::Guests { .. }
                        | WidgetType::Remotes { .. }
                        | WidgetType::Sdn
                        | WidgetType::PbsDatastores
                        | WidgetType::NodeResourceGauge { .. } => {
                            api_calls.status = true;
                        }
                        WidgetType::Subscription => api_calls.subscriptions = true,
                        WidgetType::Leaderboard { .. } => api_calls.top_entities = true,
                        WidgetType::TaskSummary { .. } => api_calls.task_statistics = true,
                        WidgetType::ResourceTree => {
                            // each list must do it itself
                        }
                        WidgetType::Map => {
                            api_calls.status = true;
                            api_calls.locations = true;
                        }
                        WidgetType::UnknownWidget { .. } => {}
                    }
                }
            }
        }
    }

    api_calls
}

impl Component for ViewComp {
    type Message = Msg;
    type Properties = View;

    fn create(ctx: &yew::Context<Self>) -> Self {
        let link = ctx.link();
        let view = ctx.props().view.clone();
        let refresh_id = match view.as_ref() {
            Some(view) => format!("view-{view}"),
            None => "dashboard".to_string(),
        };
        let refresh_config: PersistentState<RefreshConfig> =
            PersistentState::new(StorageLocation::local(refresh_config_id(&refresh_id)));

        // only query the remotes if we're the default dashboard to show the warning
        let (remote_list, _remote_list_handle) = if view.is_none() {
            let (list, handle) = link
                .context(link.callback(Msg::RemoteListUpdate))
                .expect("no remote list context");
            (Some(list), Some(handle))
        } else {
            (None, None)
        };

        let (acl_context, _acl_context_handle) = link
            .context(link.callback(Msg::UpdateAcl))
            .expect("acl context not present");

        let async_pool = AsyncPool::new();
        async_pool.send_future(link.clone(), async move {
            Msg::ViewTemplateLoaded(load_template(view).await)
        });

        let editing_state = SharedState::new(Vec::new());
        let _editing_observer =
            editing_state.add_listener(link.callback(|state: SharedState<Vec<EditingMessage>>| {
                Msg::EditingState(state.read().clone())
            }));

        Self {
            template: LoadResult::new(),
            async_pool,
            load_guard: None,

            refresh_config,
            load_finished_time: None,
            loading: true,
            show_config_window: false,
            show_create_wizard: None,
            subscriptions_dialog: false,

            editing_state,
            _editing_observer,
            update_result: LoadResult::new(),

            remote_list,
            _remote_list_handle,

            acl_context,
            _acl_context_handle,

            render_args: WidgetRenderArgs {
                status: SharedState::new(LoadResult::new()),
                top_entities: SharedState::new(LoadResult::new()),
                statistics: SharedState::new(LoadResult::new()),
                subscriptions: SharedState::new(LoadResult::new()),
                locations: SharedState::new(LoadResult::new()),
                redraw_controller: RedrawController::new(),
            },
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::ViewTemplateLoaded(view_template) => {
                self.template.update(view_template);
                self.reload(ctx);
            }
            Msg::LoadingResult(loading_result) => match loading_result {
                LoadingResult::Resources(status) => self.render_args.status.write().update(status),
                LoadingResult::TopEntities(top_entities) => {
                    self.render_args.top_entities.write().update(top_entities)
                }
                LoadingResult::TaskStatistics(task_statistics) => {
                    self.render_args.statistics.write().update(task_statistics)
                }
                LoadingResult::SubscriptionInfo(subscriptions) => {
                    self.render_args.subscriptions.write().update(subscriptions);
                }
                LoadingResult::Locations(locations) => {
                    self.render_args.locations.write().update(locations);
                }
                LoadingResult::All => {
                    self.loading = false;
                    if self.load_finished_time.is_none() {
                        // immediately trigger a "normal" reload after the first load with the
                        // configured or default max-age to ensure users sees more current data.
                        ctx.link().send_message(Msg::Reload(false));
                    }
                    self.load_finished_time = Some(Date::now() / 1000.0);
                }
            },
            Msg::CreateWizard(remote_type) => {
                self.show_create_wizard = remote_type;
            }
            Msg::Reload(force) => {
                if force {
                    self.do_reload(ctx, FORCE_RELOAD_MAX_AGE_S, false);
                } else if !self.loading {
                    // with a slow backend, periodic refreshes would otherwise pile up
                    self.reload(ctx);
                }
            }
            Msg::ConfigWindow(show) => {
                self.show_config_window = show;
            }
            Msg::UpdateConfig(dashboard_config) => {
                let (old_hours, _) = get_task_options(self.refresh_config.task_last_hours);
                self.refresh_config.update(dashboard_config);
                let (new_hours, _) = get_task_options(self.refresh_config.task_last_hours);

                if old_hours != new_hours {
                    self.reload(ctx);
                }

                self.show_config_window = false;
            }
            Msg::ShowSubscriptionsDialog(dialog) => {
                self.subscriptions_dialog = dialog;
            }
            Msg::LayoutUpdate(view_layout) => {
                let link = ctx.link().clone();
                if let Some(template) = &mut self.template.data {
                    template.layout = view_layout;
                    if let Some(view) = &ctx.props().view {
                        let view = view.to_string();
                        match serde_json::to_string(&template) {
                            Ok(layout_str) => self.async_pool.spawn(async move {
                                let params = json!({
                                    "layout": layout_str,
                                });

                                let res =
                                    http_put(format!("/config/views/{view}"), Some(params)).await;
                                link.send_message(Msg::UpdateResult(res));
                            }),
                            Err(err) => self.template.update(Err(err.into())),
                        };
                    }
                }
            }
            Msg::UpdateResult(res) => {
                self.update_result.update(res);
                // force reload after layout changed to catch new panel types
                ctx.link().send_message(Msg::Reload(true));
            }
            Msg::ForceSubscriptionUpdate => {
                self.render_args.subscriptions.write().clear();
                // as a refresh, so that it replaces a running one, whose cached subscription state
                // could otherwise overwrite the result, and periodic ones wait for it
                self.do_reload(ctx, FORCE_RELOAD_MAX_AGE_S, true);
            }
            Msg::RemoteListUpdate(remote_list) => {
                let needs_reload = match &self.remote_list {
                    Some(list) => list.is_empty() && !remote_list.is_empty(),
                    _ => false,
                };
                self.remote_list = Some(remote_list);
                if needs_reload {
                    // reset loading time to trigger a fresh reload
                    self.load_finished_time = None;
                    self.reload(ctx);
                }
            }
            Msg::EditingState(messages) => {
                for message in messages {
                    match message {
                        // the layout editor can add a subscription widget to a view that did not
                        // load it yet
                        EditingMessage::Start => {
                            if !self.layout_shows_subscriptions()
                                && !self.render_args.subscriptions.read().has_data()
                            {
                                let view = ctx.props().view.clone();
                                self.async_pool.send_future(ctx.link().clone(), async move {
                                    let res = load_subscriptions(view.as_deref(), false).await;
                                    Msg::LoadingResult(LoadingResult::SubscriptionInfo(res))
                                });
                            }
                        }
                        EditingMessage::Cancel => {
                            if !self.layout_shows_subscriptions() {
                                self.render_args.subscriptions.write().clear();
                            }
                        }
                        EditingMessage::Finish => {}
                    }
                }
                return false;
            }
            Msg::UpdateAcl(acl_context) => {
                self.acl_context = acl_context;
            }
        }
        true
    }

    fn changed(&mut self, ctx: &Context<Self>, _old_props: &Self::Properties) -> bool {
        self.async_pool = AsyncPool::new();
        self.load_guard = None;
        self.render_args.subscriptions.write().clear();
        self.load_finished_time = None;
        let view = ctx.props().view.clone();
        self.async_pool.send_future(ctx.link().clone(), async move {
            Msg::ViewTemplateLoaded(load_template(view).await)
        });
        true
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();
        let link = ctx.link();
        if !self.template.has_data() {
            return Progress::new().into();
        }

        match self.remote_list.as_ref() {
            Some(list) if list.is_empty() => {
                return Column::new()
                    .class(css::FlexFit)
                    .class(css::AlignItems::Center)
                    .class(css::JustifyContent::Center)
                    .gap(2)
                    .with_child(Container::new().with_child(empty_state(
                        "server",
                        tr!("No remotes configured yet"),
                        tr!("Add a remote to see data here."),
                    )))
                    .with_child(
                        Row::new()
                            .gap(2)
                            .with_child(
                                Button::new(tr!("Add PVE Remote"))
                                    .class(css::ColorScheme::Primary)
                                    .on_activate(
                                        link.callback(|_| Msg::CreateWizard(Some(RemoteType::Pve))),
                                    ),
                            )
                            .with_child(
                                Button::new(tr!("Add PBS Remote"))
                                    .class(css::ColorScheme::Primary)
                                    .on_activate(
                                        link.callback(|_| Msg::CreateWizard(Some(RemoteType::Pbs))),
                                    ),
                            ),
                    )
                    .with_optional_child(self.show_create_wizard.map(|remote_type| {
                        AddWizard::new(remote_type)
                            .on_close(link.callback(|_| Msg::CreateWizard(None)))
                            .on_submit(move |ctx| crate::remotes::create_remote(ctx, remote_type))
                    }))
                    .into();
            }
            _ => {}
        }

        let editing_state = props
            .view
            .as_ref()
            .is_some_and(|view| {
                self.acl_context
                    .check_privs(&["view", view], PRIV_RESOURCE_MODIFY)
            })
            .then(|| self.editing_state.clone());

        let mut view = Column::new().class(css::FlexFit).with_child(
            Container::new()
                .padding(4)
                .class("pwt-content-spacer-colors")
                .class("pwt-default-colors")
                .with_child(
                    DashboardStatusRow::new(
                        self.load_finished_time,
                        self.refresh_config
                            .refresh_interval
                            .unwrap_or(DEFAULT_REFRESH_INTERVAL_S),
                        ctx.link().callback(Msg::Reload),
                        ctx.link().callback(|_| Msg::ConfigWindow(true)),
                    )
                    .subscription_notice(props.view.is_some())
                    .editing_state(props.view.is_some().then_some(self.editing_state.clone()))
                    .layout_edit_blocked(
                        (props.view.is_some() && editing_state.is_none())
                            .then(|| tr!("Requires the {0} privilege", "Resource.Modify")),
                    ),
                ),
        );

        match self.template.data.as_ref().map(|template| &template.layout) {
            Some(ViewLayout::Rows { rows }) => {
                view.add_child(
                    RowView::new(rows.clone(), {
                        let link = ctx.link().clone();
                        let args = self.render_args.clone();
                        let refresh_config = self.refresh_config.clone();
                        move |widget: &RowWidget| {
                            render_widget(
                                link.clone(),
                                widget,
                                args.clone(),
                                refresh_config.clone(),
                            )
                        }
                    })
                    .editing_state(editing_state)
                    .on_update_layout(ctx.link().callback(Msg::LayoutUpdate)),
                );
            }
            None => {}
        }
        // fill remaining space
        view.add_child(
            Container::new()
                .class(css::Flex::Fill)
                .class("pwt-content-spacer"),
        );
        view.add_optional_child(
            self.template
                .error
                .as_ref()
                .map(|err| error_message(&err.to_string())),
        );
        view.add_optional_child(
            self.update_result
                .error
                .as_ref()
                .map(|err| error_message(&err.to_string())),
        );
        view.add_optional_child(self.show_config_window.then_some({
            let refresh_config_id = match &props.view {
                Some(view) => format!("view-{view}"),
                None => "dashboard".to_string(),
            };
            create_refresh_config_edit_window(&refresh_config_id)
                .on_close(ctx.link().callback(|_| Msg::ConfigWindow(false)))
                .on_submit({
                    let link = ctx.link().clone();
                    move |ctx: FormContext| {
                        let link = link.clone();
                        async move {
                            let data: RefreshConfig =
                                serde_json::from_value(ctx.get_submit_data())?;
                            link.send_message(Msg::UpdateConfig(data));
                            Ok(())
                        }
                    }
                })
        }));
        view.add_optional_child(self.show_create_wizard.map(|remote_type| {
            AddWizard::new(remote_type)
                .on_close(ctx.link().callback(|_| Msg::CreateWizard(None)))
                .on_submit(move |ctx| crate::remotes::create_remote(ctx, remote_type))
        }));

        view.add_optional_child(
            self.subscriptions_dialog
                .then_some(create_subscriptions_dialog(
                    self.render_args.subscriptions.clone(),
                    ctx.link().callback(|_| Msg::ShowSubscriptionsDialog(false)),
                    ctx.link().callback(|_| Msg::ForceSubscriptionUpdate),
                )),
        );

        let view_context = ViewContext {
            name: props.view.clone(),
        };

        html! {
            <ContextProvider<ViewContext> context={view_context}>
                {view}
            </ContextProvider<ViewContext>>
        }
    }
}

const DEFAULT_DASHBOARD: &str = "
    {
      \"layout\": {
        \"layout-type\": \"rows\",
        \"rows\": [
          [
            {
              \"flex\": 3.0,
              \"widget-type\": \"remotes\",
              \"show-wizard\": true
            },
            {
              \"flex\": 3.0,
              \"widget-type\": \"nodes\",
              \"remote-type\": \"pve\"
            },
            {
              \"flex\": 3.0,
              \"widget-type\": \"guests\",
              \"guest-type\": \"qemu\"
            },
            {
              \"flex\": 3.0,
              \"widget-type\": \"nodes\",
              \"remote-type\": \"pbs\"
            },
            {
              \"flex\": 3.0,
              \"widget-type\": \"guests\",
              \"guest-type\": \"lxc\"
            },
            {
              \"flex\": 3.0,
              \"widget-type\": \"pbs-datastores\"
            },
            {
              \"flex\": 5.0,
              \"widget-type\": \"subscription\"
            }
          ],
          [
            {
              \"widget-type\": \"node-resource-gauge\",
              \"remote-type\": \"pve\"
            },
            {
              \"widget-type\": \"node-resource-gauge\",
              \"remote-type\": \"pbs\"
            }
          ],
          [
            {
              \"widget-type\": \"leaderboard\",
              \"leaderboard-type\": \"guest-cpu\"
            },
            {
              \"widget-type\": \"leaderboard\",
              \"leaderboard-type\": \"node-cpu\"
            },
            {
              \"widget-type\": \"leaderboard\",
              \"leaderboard-type\": \"node-memory\"
            }
          ],
          [
            {
              \"flex\": 5.0,
              \"widget-type\": \"task-summary\",
              \"grouping\": \"category\",
              \"sorting\": \"default\"
            },
            {
              \"flex\": 5.0,
              \"widget-type\": \"task-summary\",
              \"grouping\": \"remote\",
              \"sorting\": \"failed-tasks\"
            },
            {
              \"flex\": 2.0,
              \"widget-type\": \"sdn\"
            }
          ]
        ]
      }
    }
";

async fn load_template(view: Option<AttrValue>) -> Result<ViewTemplate, Error> {
    let view_str = match view {
        Some(view) => {
            let view = percent_encode_component(view.as_str());
            let config: ViewConfig = http_get(&format!("/config/views/{view}"), None).await?;
            config.layout
        }
        None => String::new(),
    };

    let template: ViewTemplate = if view_str.is_empty() {
        serde_json::from_str(DEFAULT_DASHBOARD)?
    } else {
        serde_json::from_str(&view_str)?
    };

    Ok(template)
}

/// This adds the current view from the context to the given [`Search`] if any
pub fn add_current_view_to_search<T: yew::Component>(ctx: &yew::Context<T>, search: &mut Search) {
    if let Some((context, _)) = ctx.link().context::<ViewContext>(Callback::from(|_| {})) {
        if let Some(name) = context.name {
            search.add_term(
                SearchTerm::new(name.to_string())
                    .category(Some("view"))
                    .optional(false),
            );
        }
    }
}

fn create_unknown_widget_panel(widget_type: &str) -> Panel {
    Panel::new()
        .title(tr!("Unknown Widget"))
        .border(true)
        .with_child(
            Column::new()
                .class(css::FlexFit)
                .class(css::JustifyContent::Center)
                .class(css::AlignItems::Center)
                .with_child(
                    Row::new()
                        .gap(1)
                        .class(css::AlignItems::Center)
                        .with_child(Fa::from(Status::Warning).large_2x())
                        .with_child(span(tr!("Unknown Widget of type '{0}'", widget_type))),
                ),
        )
}
