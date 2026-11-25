use std::collections::HashMap;
use std::rc::Rc;

use anyhow::Error;
use futures::join;
use gloo_timers::callback::Interval;
use http::StatusCode;
use js_sys::Date;
use serde_json::{Value, json};
use yew::virtual_dom::{VComp, VNode};

use proxmox_client::ApiResponseData;
use proxmox_yew_comp::percent_encoding::percent_encode_component;
use proxmox_yew_comp::{
    AclContext, BulkGuestAction, Status, TaskViewer, http_get, http_get_full, http_put,
};
use pwt::css;
use pwt::prelude::*;
use pwt::props::StorageLocation;
use pwt::state::{PersistentState, SharedState};
use pwt::widget::container::span;
use pwt::widget::{Button, Fa, Panel, Row};
use pwt::widget::{Column, Container, Progress, error_message, form::FormContext};
use pwt::{AsyncAbortGuard, AsyncPool};

use crate::dashboard::refresh_config_edit::{
    DEFAULT_MAX_AGE_S, DEFAULT_REFRESH_INTERVAL_S, FORCE_RELOAD_MAX_AGE_S, INITIAL_MAX_AGE_S,
    RefreshConfig, refresh_config_id,
};
use crate::dashboard::subscription_info::create_subscriptions_dialog;
use crate::dashboard::{
    DashboardStatusRow, create_ceph_panel, create_gauge_panel, create_guest_panel,
    create_map_panel, create_node_panel, create_pbs_datastores_panel,
    create_refresh_config_edit_window, create_remote_panel, create_resource_tree, create_sdn_panel,
    create_subscription_panel, create_task_summary_panel, create_title_with_icon,
    create_top_entities_panel, create_updates_panel,
};
use crate::dashboard::{node_attention, task_list, tasks::get_task_options};
use crate::guests::GuestEntry;
use crate::pve::blocked_reason;
use crate::remotes::AddWizard;
use crate::renderer::empty_state;
use crate::widget::{BulkActionWindow, RedrawController, bulk_action_disabled_reason};
use crate::{LoadResult, RemoteList, pdm_client};

use pdm_api_types::ceph::CephClusterListEntry;
use pdm_api_types::remote_updates::UpdateSummary;
use pdm_api_types::remotes::RemoteType;
use pdm_api_types::resource::{
    GuestType, RemoteResources, Resource, ResourceType, ResourcesStatus,
};
use pdm_api_types::subscription::RemoteSubscriptions;
use pdm_api_types::views::{
    LeaderboardType, NodeResourceType, RowWidget, TaskListMode, TaskSummaryGrouping, ViewConfig,
    ViewLayout, ViewTemplate, WidgetType,
};
use pdm_api_types::{
    CachedLocationInfo, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY, RemoteUpid, RunningMigration,
    TaskFilters, TaskListItem, TaskStatistics,
};
use pdm_client::types::TopEntities;
use pdm_search::{Search, SearchTerm};

mod row_view;
pub use row_view::RowView;

mod row_element;

mod widget_options;

#[derive(Debug, Clone, PartialEq, Copy)]
pub enum EditingMessage {
    Start,
    Cancel,
    Finish,
}

/// The state of the layout editor of a custom view.
#[derive(Debug, Clone, PartialEq, Copy)]
pub enum LayoutEditState {
    Idle,
    /// Loading the saved layout and its digest to start editing from.
    Loading,
    Editing,
    /// Saving the edited layout and loading it again.
    Saving,
}

impl LayoutEditState {
    /// Returns the state after a click on an editor button, `None` if it does not apply now.
    fn on_edit(self, message: EditingMessage) -> Option<Self> {
        match (self, message) {
            (Self::Idle, EditingMessage::Start) => Some(Self::Loading),
            (Self::Editing, EditingMessage::Finish) => Some(Self::Saving),
            (Self::Editing, EditingMessage::Cancel) => Some(Self::Idle),
            _ => None,
        }
    }
}

#[derive(Properties, PartialEq)]
pub struct View {
    view: Option<AttrValue>,
    /// Whether the user may open a view, which the empty state of the dashboard then points to.
    #[prop_or_default]
    has_views: bool,
}

impl From<View> for VNode {
    fn from(val: View) -> Self {
        let comp = VComp::new::<ViewComp>(Rc::new(val), None);
        VNode::from(comp)
    }
}

impl View {
    pub fn new(view: impl Into<Option<AttrValue>>) -> Self {
        Self {
            view: view.into(),
            has_views: false,
        }
    }

    pub fn has_views(mut self, has_views: bool) -> Self {
        self.has_views = has_views;
        self
    }
}

#[derive(PartialEq, Clone)]
/// Used to provide the current view name via a [`ContextProvider`]
pub struct ViewContext {
    pub name: Option<AttrValue>,
}

pub enum LoadingResult {
    Resources(Result<ResourcesStatus, Error>),
    /// The calculated leaderboards with their data.
    TopEntities(Result<(Vec<LeaderboardType>, TopEntities), proxmox_client::Error>),
    TaskList(TaskListMode, Result<Vec<TaskListItem>, Error>),
    TaskStatistics(Result<TaskStatistics, Error>),
    SubscriptionInfo(Result<Vec<RemoteSubscriptions>, Error>),
    Locations(Result<HashMap<String, CachedLocationInfo>, Error>),
    Migrations(Result<Vec<RunningMigration>, Error>),
    Updates(Result<(bool, UpdateSummary), Error>),
    CephClusters(Result<Vec<CephClusterListEntry>, Error>),
    ViewGuests(Result<Rc<Vec<GuestEntry>>, Error>),
    Nodes(Result<Vec<RemoteResources>, Error>),
    All,
}

pub enum Msg {
    ViewTemplateLoaded(Result<(ViewTemplate, Option<Value>), Error>),
    LoadingResult(LoadingResult),
    CreateWizard(Option<RemoteType>),
    RemoteAdded,
    Reload(bool),       // force
    ConfigWindow(bool), // show
    UpdateConfig(RefreshConfig),
    ShowSubscriptionsDialog(bool),
    /// Open the bulk action dialog for the guests of a view, or close it with `None`.
    BulkAction(Option<BulkGuestAction>),
    /// Open the task progress viewer for a started single-remote bulk task, or close with `None`.
    ShowTask(Option<(RemoteUpid, Option<i64>)>),
    Edit(EditingMessage),
    LayoutUpdate(ViewLayout),
    LayoutSaved(
        Result<(), Error>,
        Result<(ViewTemplate, Option<Value>), Error>,
        ViewTemplate,
    ),
    ForceSubscriptionUpdate,
    ReloadMigrations,
    RemoteListUpdate(RemoteList),
    UpdateAcl(AclContext),
}

struct ViewComp {
    template: LoadResult<ViewTemplate, Error>,
    template_digest: Option<Value>,

    render_args: WidgetRenderArgs,
    migrations_loading: bool,
    _migration_timer: Interval,
    refresh_config: PersistentState<RefreshConfig>,

    async_pool: AsyncPool,
    // replaced by every refresh to abort the running one, so stale data cannot overwrite newer data
    load_guard: Option<AsyncAbortGuard>,
    loading: bool,
    load_finished_time: Option<f64>,
    show_config_window: bool,
    show_create_wizard: Option<RemoteType>,
    subscriptions_dialog: bool,
    /// Proxmox VE guests shown by the view, used as scope for bulk actions.
    view_guests: LoadResult<Rc<Vec<GuestEntry>>, Error>,
    /// Open bulk action dialog with the action and view guests captured when chosen.
    bulk_dialog: Option<(BulkGuestAction, Rc<Vec<GuestEntry>>)>,
    /// Open task viewer for a single-remote bulk action started from this view.
    shown_task: Option<(RemoteUpid, Option<i64>)>,

    remote_list: Option<RemoteList>,
    _remote_list_handle: Option<ContextHandle<RemoteList>>,

    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
    /// Whether the privileges changed since the dashboard was created, so that they are the current
    /// ones and not a copy that the browser kept.
    acl_updated: bool,
    /// Whether the status was refused for lack of privileges.
    status_refused: bool,

    layout_edit: LayoutEditState,
    editing_state: SharedState<Vec<EditingMessage>>,
    update_result: LoadResult<(), Error>,
}

#[derive(Clone)]
struct WidgetRenderArgs {
    status: SharedState<LoadResult<ResourcesStatus, Error>>,
    subscriptions: SharedState<LoadResult<Vec<RemoteSubscriptions>, Error>>,
    top_entities:
        SharedState<LoadResult<(Vec<LeaderboardType>, TopEntities), proxmox_client::Error>>,
    statistics: SharedState<LoadResult<TaskStatistics, Error>>,
    task_lists: SharedState<HashMap<TaskListMode, LoadResult<Vec<TaskListItem>, Error>>>,
    locations: SharedState<LoadResult<HashMap<String, CachedLocationInfo>, Error>>,
    migrations: SharedState<LoadResult<Vec<RunningMigration>, Error>>,
    updates: SharedState<LoadResult<(bool, UpdateSummary), Error>>,
    nodes: SharedState<LoadResult<Vec<RemoteResources>, Error>>,
    ceph_clusters: SharedState<LoadResult<Vec<CephClusterListEntry>, Error>>,
    redraw_controller: RedrawController,
}

fn render_widget(
    link: yew::html::Scope<ViewComp>,
    item: &RowWidget,
    render_args: WidgetRenderArgs,
    refresh_config: RefreshConfig,
    acl: &AclContext,
) -> Html {
    let WidgetRenderArgs {
        status,
        subscriptions,
        top_entities,
        statistics,
        task_lists,
        locations,
        migrations,
        updates,
        nodes,
        ceph_clusters,
        redraw_controller,
    } = render_args;

    let (task_hours, task_since) = get_task_options(refresh_config.task_last_hours);

    let may_audit_remotes = acl.any_privs_below(&["resource"], PRIV_RESOURCE_AUDIT);
    let mut widget = match &item.r#type {
        WidgetType::NodeAttention => node_attention::panel(
            &nodes.read(),
            &updates.read(),
            acl,
            Callback::from(move |(remote, node): (String, Resource)| {
                crate::navigate_to(&link, &remote, Some(&node))
            }),
        ),
        WidgetType::Nodes { remote_type } => create_node_panel(*remote_type, status),
        WidgetType::Guests { guest_type } => {
            create_guest_panel(guest_type.map(|g| g.into()), status)
        }
        WidgetType::Remotes { show_wizard } => {
            let show_wizard = *show_wizard && acl.check_privs(&["resource"], PRIV_RESOURCE_MODIFY);
            create_remote_panel(
                status,
                show_wizard.then_some(link.callback(|_| Msg::CreateWizard(Some(RemoteType::Pve)))),
                show_wizard.then_some(link.callback(|_| Msg::CreateWizard(Some(RemoteType::Pbs)))),
            )
        }
        WidgetType::PbsDatastores => create_pbs_datastores_panel(status),
        WidgetType::Subscription => create_subscription_panel(
            subscriptions.clone(),
            link.clone()
                .callback(move |_| Msg::ShowSubscriptionsDialog(true)),
        ),
        WidgetType::Sdn => create_sdn_panel(status),
        WidgetType::Leaderboard {
            leaderboard_type,
            graph_type,
        } => create_top_entities_panel(top_entities, *leaderboard_type, *graph_type),
        WidgetType::TaskList { mode } => {
            let open = link.callback(|task| Msg::ShowTask(Some(task)));
            if *mode == TaskListMode::Migrations {
                task_list::migrations_panel(&migrations.read(), acl, open)
            } else {
                task_list::tasks_panel(task_lists.read().get(mode), *mode, acl, open)
            }
        }
        WidgetType::TaskSummary { grouping } => {
            let remotes = match grouping {
                TaskSummaryGrouping::Category => None,
                TaskSummaryGrouping::Remote => Some(5),
            };
            create_task_summary_panel(statistics, remotes, task_since)
        }
        WidgetType::ResourceTree => create_resource_tree(redraw_controller),
        WidgetType::NodeResourceGauge {
            resource,
            remote_type,
        } => create_gauge_panel(*resource, *remote_type, status),
        WidgetType::Map => create_map_panel(status, locations, migrations),
        // their overview pages need access to the remotes, which a view does not grant
        WidgetType::Updates => create_updates_panel(updates, may_audit_remotes),
        WidgetType::Ceph => create_ceph_panel(ceph_clusters, may_audit_remotes),
        WidgetType::UnknownWidget { widget_type, .. } => create_unknown_widget_panel(widget_type),
    };

    let (icon, default_title) = default_widget_title(&item.r#type, task_hours);
    if let Some(title) = item.title.clone().or(default_title) {
        match icon {
            Some(icon) => widget.set_title(create_title_with_icon(icon, title)),
            None => widget.set_title(title),
        }
    }

    widget.border(false).class(css::FlexFit).into()
}

/// Returns the display label for a leaderboard ranking.
fn leaderboard_label(leaderboard_type: LeaderboardType) -> String {
    match leaderboard_type {
        LeaderboardType::GuestCpu => tr!("Guests With the Highest CPU Usage"),
        LeaderboardType::GuestMemory => tr!("Guests With the Highest Memory Usage"),
        LeaderboardType::GuestNetIn => tr!("Guests With the Highest Network Input"),
        LeaderboardType::GuestNetOut => tr!("Guests With the Highest Network Output"),
        LeaderboardType::GuestDiskRead => tr!("Guests With the Highest Disk Read Rate"),
        LeaderboardType::GuestDiskWrite => tr!("Guests With the Highest Disk Write Rate"),
        LeaderboardType::NodeCpu => tr!("Nodes With the Highest CPU Usage"),
        LeaderboardType::NodeMemory => tr!("Nodes With the Highest Memory Usage"),
        LeaderboardType::StorageUsage => tr!("Storages With the Highest Usage"),
    }
}

/// Returns the default icon and title of a widget, if it has any.
fn default_widget_title(
    widget_type: &WidgetType,
    task_hours: u32,
) -> (Option<&'static str>, Option<String>) {
    let (icon, title) = match widget_type {
        WidgetType::NodeAttention => ("wrench", tr!("Nodes Needing Attention")),
        WidgetType::Nodes { remote_type } => match remote_type {
            Some(RemoteType::Pve) => ("building", tr!("Virtual Environment Nodes")),
            Some(RemoteType::Pbs) => ("building-o", tr!("Backup Server Nodes")),
            None => ("building", tr!("Nodes")),
        },
        WidgetType::Guests { guest_type } => match guest_type {
            Some(GuestType::Qemu) => ("desktop", tr!("Virtual Machines")),
            Some(GuestType::Lxc) => ("cubes", tr!("Linux Containers")),
            None => ("desktop", tr!("Guests")),
        },
        WidgetType::PbsDatastores => ("database", tr!("Backup Server Datastores")),
        WidgetType::Remotes { .. } => ("server", tr!("Remotes")),
        WidgetType::Subscription => ("ticket", tr!("Remote Subscription Status")),
        WidgetType::Sdn => ("sdn", tr!("SDN Zones")),
        WidgetType::Leaderboard {
            leaderboard_type, ..
        } => {
            let icon = match leaderboard_type {
                LeaderboardType::GuestCpu
                | LeaderboardType::GuestMemory
                | LeaderboardType::GuestNetIn
                | LeaderboardType::GuestNetOut
                | LeaderboardType::GuestDiskRead
                | LeaderboardType::GuestDiskWrite => "desktop",
                LeaderboardType::NodeCpu | LeaderboardType::NodeMemory => "building",
                LeaderboardType::StorageUsage => "database",
            };
            (icon, leaderboard_label(*leaderboard_type))
        }
        WidgetType::TaskList { mode } => (
            "list",
            match mode {
                TaskListMode::Failed => tr!("Failed Tasks (Last {0}h)", task_hours),
                TaskListMode::Running => tr!("Running Tasks"),
                TaskListMode::Migrations => tr!("Running Migrations"),
            },
        ),
        WidgetType::TaskSummary { grouping } => match grouping {
            TaskSummaryGrouping::Category => (
                "list",
                tr!("Task Summary by Category (Last {0}h)", task_hours),
            ),
            TaskSummaryGrouping::Remote => (
                "list",
                tr!(
                    "Task Summary Sorted by Failed Tasks (Last {0}h)",
                    task_hours
                ),
            ),
        },
        WidgetType::NodeResourceGauge {
            resource,
            remote_type,
        } => {
            let (icon, title) = match resource {
                Some(NodeResourceType::Cpu) => ("cpu", tr!("CPU Usage")),
                Some(NodeResourceType::Memory) => ("memory", tr!("Memory Usage")),
                Some(NodeResourceType::Storage) => ("database", tr!("Storage Usage")),
                None => ("tachometer", tr!("Resource Usage")),
            };
            let title = match remote_type {
                Some(RemoteType::Pve) => tr!("{0} - Virtual Environment", &title),
                Some(RemoteType::Pbs) => tr!("{0} - Backup Server", &title),
                None => title,
            };
            (icon, title)
        }
        WidgetType::Updates => ("refresh", tr!("Remote Updates")),
        WidgetType::Ceph => ("ceph", tr!("Ceph Clusters")),
        WidgetType::ResourceTree => return (None, Some(tr!("Resources"))),
        WidgetType::Map => return (None, None),
        WidgetType::UnknownWidget { .. } => return (None, Some(tr!("Unknown Widget"))),
    };

    (Some(icon), Some(title))
}

// Migrations come and go much faster than the other data changes. The server finds migrations that
// it did not start about every 20 seconds, so polling more often than this gains little.
const MIGRATION_REFRESH_INTERVAL_MS: u32 = 2000;

impl ViewComp {
    /// Whether the user may see any remote outside of a view.
    fn may_audit_remotes(&self) -> bool {
        self.acl_context
            .any_privs_below(&["resource"], PRIV_RESOURCE_AUDIT)
    }

    fn remote_access(&self) -> RemoteAccess {
        if self.status_refused {
            RemoteAccess::No
        } else if self.may_audit_remotes() {
            RemoteAccess::Yes
        } else if self.acl_updated {
            RemoteAccess::No
        } else {
            RemoteAccess::Unknown
        }
    }

    fn add_wizard(&self, ctx: &yew::Context<Self>) -> Option<AddWizard> {
        self.show_create_wizard.map(|remote_type| {
            let link = ctx.link().clone();
            let catalog = crate::folders::FolderCatalog::get(ctx.link());
            AddWizard::new(remote_type)
                .on_close(ctx.link().callback(|_| Msg::CreateWizard(None)))
                .on_submit(move |data| {
                    let link = link.clone();
                    let catalog = catalog.clone();
                    async move {
                        crate::remotes::create_remote(data, remote_type).await?;
                        catalog.refresh();
                        link.send_message(Msg::RemoteAdded);
                        Ok(())
                    }
                })
        })
    }

    fn may_edit_layout(&self, ctx: &yew::Context<Self>) -> bool {
        ctx.props().view.as_ref().is_some_and(|view| {
            self.acl_context
                .check_privs(&["view", view], PRIV_RESOURCE_MODIFY)
        })
    }

    fn apply_template(
        &mut self,
        ctx: &yew::Context<Self>,
        result: Result<(ViewTemplate, Option<Value>), Error>,
    ) {
        let template = result.map(|(template, digest)| {
            self.template_digest = digest;
            template
        });
        self.template.update(template);
        self.reload(ctx);
    }

    fn layout_shows_subscriptions(&self) -> bool {
        self.template
            .data
            .as_ref()
            .is_some_and(|data| required_api_calls(&data.layout).subscriptions)
    }

    fn resume_editing(&mut self, ctx: &yew::Context<Self>) {
        if self.may_edit_layout(ctx) {
            self.editing_state.write().push(EditingMessage::Start);
            self.layout_edit = LayoutEditState::Editing;
        } else {
            self.layout_edit = LayoutEditState::Idle;
        }
    }

    fn reload_migrations(&mut self, ctx: &yew::Context<Self>) {
        let required = self
            .template
            .data
            .as_ref()
            .is_some_and(|template| required_api_calls(&template.layout).migrations);
        // skip a turn instead of piling up requests when loading takes longer than the interval,
        // and while nobody can see the result anyway
        if !required || self.migrations_loading || gloo_utils::document().hidden() {
            return;
        }

        self.migrations_loading = true;
        let link = ctx.link().clone();
        let view = ctx.props().view.clone();
        self.async_pool.spawn(async move {
            let res = pdm_client()
                .running_migrations(view.as_deref())
                .await
                .map_err(Error::from);
            link.send_message(Msg::LoadingResult(LoadingResult::Migrations(res)));
        });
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
            // without access to any remote, the default dashboard only shows its empty state
            let required = if ctx.props().view.is_none() && self.remote_access() == RemoteAccess::No
            {
                RequiredApiCalls::default()
            } else {
                let mut required = required_api_calls(&data.layout);
                // The editor can add a map before its layout is saved. Load its points along
                // with the saved widgets when opening the editor.
                if self.layout_edit == LayoutEditState::Loading
                    || (self.layout_edit == LayoutEditState::Editing
                        && !self.render_args.locations.read().has_data())
                {
                    required.locations = true;
                    required.status = true;
                }
                required
            };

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
                    if !required.leaderboards.is_empty() {
                        // older servers cannot select lists, so only select them if necessary
                        let selection = required
                            .leaderboards
                            .iter()
                            .any(|list| !LeaderboardType::DEFAULT_LISTS.contains(list))
                            .then_some(required.leaderboards.as_slice());
                        let client: pdm_client::PdmClient<Rc<proxmox_yew_comp::HttpClientWasm>> =
                            pdm_client();
                        let res = client
                            .get_top_entities(view.as_ref().map(|view| view.as_str()), selection)
                            .await;
                        let lists = selection.unwrap_or(LeaderboardType::DEFAULT_LISTS);
                        let res = res.map(|entities| (lists.to_vec(), entities));
                        link.send_message(Msg::LoadingResult(LoadingResult::TopEntities(res)));
                    }
                };

                let tasks_future = async {
                    if required.task_statistics {
                        let filters = TaskFilters {
                            since: Some(since),
                            limit: 0,
                            ..Default::default()
                        };
                        let res = pdm_client()
                            .remote_task_statistics(&filters, None, view.as_deref(), None)
                            .await
                            .map_err(Error::from);
                        link.send_message(Msg::LoadingResult(LoadingResult::TaskStatistics(res)));
                    }
                };

                let lists_future =
                    futures::future::join_all(required.task_lists.iter().map(|&mode| {
                        let view = view.as_deref();
                        let link = &link;
                        async move {
                            let res = pdm_client()
                                .list_remote_tasks(
                                    &task_list::filters(mode, since),
                                    None,
                                    None,
                                    None,
                                    view,
                                    None,
                                )
                                .await
                                .map_err(Error::from);
                            link.send_message(Msg::LoadingResult(LoadingResult::TaskList(
                                mode, res,
                            )));
                        }
                    }));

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

                let updates_future = async {
                    if required.updates {
                        let res = pdm_client()
                            .remote_update_summary_with_kernel(
                                view.as_deref(),
                                None,
                                required.node_attention,
                            )
                            .await
                            .map(|summary| (required.node_attention, summary))
                            .map_err(Error::from);
                        link.send_message(Msg::LoadingResult(LoadingResult::Updates(res)));
                    }
                };

                let ceph_future = async {
                    if required.ceph_clusters {
                        let res = pdm_client()
                            .list_ceph_clusters(view.as_deref())
                            .await
                            .map_err(Error::from);
                        link.send_message(Msg::LoadingResult(LoadingResult::CephClusters(res)));
                    }
                };

                let inventory_future = async {
                    if let Some(view) = view.as_deref() {
                        let mut res = pdm_client()
                            .resources(Some(max_age), Some(view), None)
                            .await;
                        if required.node_attention {
                            let nodes = res
                                .as_mut()
                                .map(|remotes| extract_nodes(remotes))
                                .map_err(|err| Error::msg(crate::error_text(err)));
                            link.send_message(Msg::LoadingResult(LoadingResult::Nodes(nodes)));
                        }
                        link.send_message(Msg::LoadingResult(LoadingResult::ViewGuests(
                            res.map(extract_view_guests).map_err(Error::from),
                        )));
                    } else if required.node_attention {
                        let nodes = pdm_client()
                            .resources_by_type(Some(max_age), ResourceType::Node, None, None, None)
                            .await
                            .map_err(Error::from);
                        link.send_message(Msg::LoadingResult(LoadingResult::Nodes(nodes)));
                    }
                };

                join!(
                    status_future,
                    entities_future,
                    tasks_future,
                    lists_future,
                    subs_future,
                    location_future,
                    updates_future,
                    ceph_future,
                    inventory_future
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
    leaderboards: Vec<LeaderboardType>,
    task_statistics: bool,
    task_lists: Vec<TaskListMode>,
    migration_list: bool,
    subscriptions: bool,
    locations: bool,
    migrations: bool,
    updates: bool,
    node_attention: bool,
    ceph_clusters: bool,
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
                        WidgetType::Leaderboard {
                            leaderboard_type, ..
                        } => {
                            if !api_calls.leaderboards.contains(&leaderboard_type) {
                                api_calls.leaderboards.push(leaderboard_type);
                            }
                        }
                        WidgetType::TaskList {
                            mode: TaskListMode::Migrations,
                        } => {
                            api_calls.migrations = true;
                            api_calls.migration_list = true;
                        }
                        WidgetType::TaskList { mode } => {
                            if !api_calls.task_lists.contains(&mode) {
                                api_calls.task_lists.push(mode);
                            }
                        }
                        WidgetType::TaskSummary { .. } => api_calls.task_statistics = true,
                        WidgetType::ResourceTree => {
                            // each list must do it itself
                        }
                        WidgetType::Map => {
                            api_calls.status = true;
                            api_calls.locations = true;
                            api_calls.migrations = true;
                        }
                        WidgetType::NodeAttention => {
                            api_calls.node_attention = true;
                            api_calls.updates = true;
                        }
                        WidgetType::Updates => api_calls.updates = true,
                        WidgetType::Ceph => api_calls.ceph_clusters = true,
                        WidgetType::UnknownWidget { .. } => {}
                    }
                }
            }
        }
    }

    api_calls
}

/// Whether the user may see any remote outside of a view.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RemoteAccess {
    Yes,
    No,
    /// The privileges say no, but they can be the outdated copy of an earlier session or of another
    /// user, which the browser keeps until the current ones are loaded.
    Unknown,
}

/// What the default dashboard shows.
#[derive(Debug, PartialEq)]
enum DefaultDashboard {
    Loading,
    /// The empty state, as there is no remote to show.
    Empty,
    Widgets,
}

/// Returns what the default dashboard shows for the access of the user and the loaded status.
///
/// With access, only a status that loaded without an error can tell that there is no remote:
/// before it loads, nothing is known yet, and on an error, the widgets show it and keep refreshing,
/// which the empty state does not. With unknown access, the empty state waits for the privileges,
/// as they decide which one applies.
fn default_dashboard(
    access: RemoteAccess,
    status: &LoadResult<ResourcesStatus, Error>,
) -> DefaultDashboard {
    let no_remotes = status.error.is_none()
        && status
            .data
            .as_ref()
            .is_some_and(|status| status.remotes + status.failed_remotes == 0);
    match access {
        RemoteAccess::No => DefaultDashboard::Empty,
        RemoteAccess::Unknown if no_remotes || !status.has_data() => DefaultDashboard::Loading,
        _ if no_remotes => DefaultDashboard::Empty,
        _ => DefaultDashboard::Widgets,
    }
}

/// Whether a request was refused for lack of privileges.
pub(super) fn is_forbidden(err: &Error) -> bool {
    matches!(
        err.downcast_ref::<proxmox_client::Error>(),
        Some(proxmox_client::Error::Api(StatusCode::FORBIDDEN, _))
    )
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

        // the default dashboard reloads when the first remotes appear, to leave its empty state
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

        Self {
            template: LoadResult::new(),
            template_digest: None,
            async_pool,
            load_guard: None,

            refresh_config,
            load_finished_time: None,
            loading: true,
            show_config_window: false,
            show_create_wizard: None,
            subscriptions_dialog: false,
            view_guests: LoadResult::new(),
            bulk_dialog: None,
            shown_task: None,

            layout_edit: LayoutEditState::Idle,
            editing_state: SharedState::new(Vec::new()),
            update_result: LoadResult::new(),

            remote_list,
            _remote_list_handle,

            acl_context,
            _acl_context_handle,
            acl_updated: false,
            status_refused: false,

            render_args: WidgetRenderArgs {
                status: SharedState::new(LoadResult::new()),
                top_entities: SharedState::new(LoadResult::new()),
                statistics: SharedState::new(LoadResult::new()),
                task_lists: SharedState::new(HashMap::new()),
                subscriptions: SharedState::new(LoadResult::new()),
                locations: SharedState::new(LoadResult::new()),
                migrations: SharedState::new(LoadResult::new()),
                updates: SharedState::new(LoadResult::new()),
                nodes: SharedState::new(LoadResult::new()),
                ceph_clusters: SharedState::new(LoadResult::new()),
                redraw_controller: RedrawController::new(),
            },
            migrations_loading: false,
            _migration_timer: Interval::new(MIGRATION_REFRESH_INTERVAL_MS, {
                let link = link.clone();
                move || link.send_message(Msg::ReloadMigrations)
            }),
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::ViewTemplateLoaded(result) => {
                let loaded = result.is_ok();
                self.apply_template(ctx, result);
                // don't wait for the next turn of the timer
                self.reload_migrations(ctx);
                if self.layout_edit == LayoutEditState::Loading {
                    if loaded {
                        self.resume_editing(ctx);
                    } else {
                        self.layout_edit = LayoutEditState::Idle;
                    }
                }
            }
            Msg::LoadingResult(loading_result) => match loading_result {
                LoadingResult::Resources(status) => {
                    self.status_refused = matches!(&status, Err(err) if is_forbidden(err));
                    self.render_args.status.write().update(status);
                }
                LoadingResult::TopEntities(top_entities) => {
                    self.render_args.top_entities.write().update(top_entities)
                }
                LoadingResult::TaskList(mode, result) => self
                    .render_args
                    .task_lists
                    .write()
                    .entry(mode)
                    .or_default()
                    .update(result),
                LoadingResult::TaskStatistics(task_statistics) => {
                    self.render_args.statistics.write().update(task_statistics)
                }
                LoadingResult::SubscriptionInfo(subscriptions) => {
                    self.render_args.subscriptions.write().update(subscriptions);
                }
                LoadingResult::Locations(locations) => {
                    self.render_args.locations.write().update(locations);
                }
                LoadingResult::Migrations(migrations) => {
                    self.migrations_loading = false;
                    let error_text = |migrations: &SharedState<LoadResult<_, Error>>| {
                        migrations.read().error.as_ref().map(crate::error_text)
                    };
                    let old_error = error_text(&self.render_args.migrations);
                    let list_changed = self.template.data.as_ref().is_some_and(|template| {
                        required_api_calls(&template.layout).migration_list
                    }) && self.render_args.migrations.read().data.as_ref()
                        != migrations.as_ref().ok();
                    {
                        let mut result = self.render_args.migrations.write();
                        // a failed load does not tell which migrations still run, so show none
                        // instead of ones that may have finished long ago
                        if migrations.is_err() {
                            result.data = None;
                        }
                        result.update(migrations);
                    }
                    // The map follows the migrations on its own.
                    return list_changed || error_text(&self.render_args.migrations) != old_error;
                }
                LoadingResult::Updates(updates) => {
                    self.render_args.updates.write().update(updates);
                }
                LoadingResult::CephClusters(clusters) => {
                    self.render_args.ceph_clusters.write().update(clusters);
                }
                LoadingResult::Nodes(nodes) => self.render_args.nodes.write().update(nodes),
                LoadingResult::ViewGuests(guests) => {
                    self.view_guests.update(guests);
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
            Msg::ReloadMigrations => {
                self.reload_migrations(ctx);
                return false;
            }
            Msg::CreateWizard(remote_type) => {
                self.show_create_wizard = remote_type;
            }
            // The remote list, which reloads the dashboard when the first remote appears, only
            // notices the new remote with its next poll. Until the reload finished, a status
            // without remotes would keep the empty state.
            Msg::RemoteAdded => {
                let status = &self.render_args.status;
                let no_remotes = status
                    .read()
                    .data
                    .as_ref()
                    .is_some_and(|status| status.remotes + status.failed_remotes == 0);
                if no_remotes {
                    status.write().clear();
                }
                self.reload(ctx);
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
            Msg::BulkAction(action) => {
                self.bulk_dialog = action.and_then(|action| {
                    self.view_guests.data.clone().map(|guests| (action, guests))
                });
            }
            Msg::ShowTask(upid) => self.shown_task = upid,
            Msg::Edit(message) => {
                let Some(state) = self.layout_edit.on_edit(message) else {
                    return false;
                };
                self.layout_edit = state;
                match message {
                    // start from the saved layout and its current digest, so that only changes
                    // made while editing conflict
                    EditingMessage::Start => {
                        let view = ctx.props().view.clone();
                        self.async_pool.send_future(ctx.link().clone(), {
                            let view = view.clone();
                            async move { Msg::ViewTemplateLoaded(load_template(view).await) }
                        });
                        // the layout editor can add a subscription widget to a view that did not
                        // load it yet
                        if !self.layout_shows_subscriptions()
                            && !self.render_args.subscriptions.read().has_data()
                        {
                            self.async_pool.send_future(ctx.link().clone(), async move {
                                let res = load_subscriptions(view.as_deref(), false).await;
                                Msg::LoadingResult(LoadingResult::SubscriptionInfo(res))
                            });
                        }
                    }
                    EditingMessage::Cancel => {
                        // an error of a failed save does not apply to the saved layout
                        self.update_result.clear();
                        if !self.layout_shows_subscriptions() {
                            self.render_args.subscriptions.write().clear();
                        }
                        self.editing_state.write().push(message);
                    }
                    EditingMessage::Finish => self.editing_state.write().push(message),
                }
            }
            Msg::LayoutUpdate(view_layout) => {
                let (Some(template), Some(view)) = (&self.template.data, &ctx.props().view) else {
                    self.layout_edit = LayoutEditState::Idle;
                    return true;
                };
                let mut template = template.clone();
                template.layout = view_layout;
                let view = view.clone();
                let digest = self.template_digest.clone();
                self.async_pool.send_future(ctx.link().clone(), async move {
                    let result = save_template(&view, &template, digest).await;
                    // load the result, saving changes the digest and a failure may be due to a
                    // concurrent change
                    let loaded = load_template(Some(view)).await;
                    Msg::LayoutSaved(result, loaded, template)
                });
            }
            Msg::LayoutSaved(result, loaded, submitted) => {
                let saved = result.is_ok();
                self.update_result.update(result);
                if saved {
                    match loaded {
                        Ok(loaded) => self.apply_template(ctx, Ok(loaded)),
                        Err(err) => {
                            self.apply_template(ctx, Ok((submitted, None)));
                            self.template.error = Some(err);
                        }
                    }
                    self.layout_edit = LayoutEditState::Idle;
                } else {
                    // Keep editing the layout that could not be saved. Taking the current digest
                    // lets a second attempt succeed, while the shown template stays unchanged so
                    // that it cannot replace the edited layout.
                    if let Ok((_, digest)) = loaded {
                        // the save was refused for a change made since editing started
                        if digest != self.template_digest {
                            self.update_result.update(Err(Error::msg(tr!(
                                "The views were changed in the meantime. Finish editing again to save this layout anyway, replacing changes made to it since editing started."
                            ))));
                        }
                        self.template_digest = digest;
                    }
                    self.resume_editing(ctx);
                }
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
            Msg::UpdateAcl(acl_context) => {
                let access = self.remote_access();
                self.acl_context = acl_context;
                self.acl_updated = true;
                // current privileges overrule an earlier refusal
                if self.may_audit_remotes() {
                    self.status_refused = false;
                }
                // the default dashboard loads nothing while it knows of no access
                if ctx.props().view.is_none()
                    && access == RemoteAccess::No
                    && self.remote_access() == RemoteAccess::Yes
                {
                    self.load_finished_time = None;
                    self.reload(ctx);
                }
                // the layout editor drops its changes itself once it loses the editing state
                if self.layout_edit == LayoutEditState::Editing && !self.may_edit_layout(ctx) {
                    self.layout_edit = LayoutEditState::Idle;
                }
            }
        }
        true
    }

    fn changed(&mut self, ctx: &Context<Self>, old_props: &Self::Properties) -> bool {
        // the list of views only changes the empty state
        if ctx.props().view == old_props.view {
            return true;
        }
        // this aborts a running save or load of the layout editor too
        self.async_pool = AsyncPool::new();
        if self.layout_edit == LayoutEditState::Editing {
            self.editing_state.write().push(EditingMessage::Cancel);
        }
        self.layout_edit = LayoutEditState::Idle;
        self.load_guard = None;
        self.render_args.locations.write().clear();
        self.render_args.subscriptions.write().clear();
        self.render_args.top_entities.write().clear();
        self.render_args.task_lists.write().clear();
        self.render_args.nodes.write().clear();
        self.render_args.updates.write().clear();
        // the old pool took a pending request with it
        self.migrations_loading = false;
        // they belong to the old view
        self.render_args.migrations.write().clear();
        self.load_finished_time = None;
        self.status_refused = false;
        self.view_guests.clear();
        self.bulk_dialog = None;
        self.shown_task = None;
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

        let may_add_remotes = self
            .acl_context
            .check_privs(&["resource"], PRIV_RESOURCE_MODIFY);
        let acl = self.acl_context.clone();

        let state = match props.view {
            Some(_) => DefaultDashboard::Widgets,
            None => default_dashboard(self.remote_access(), &self.render_args.status.read()),
        };
        if state == DefaultDashboard::Loading {
            return Progress::new().into();
        }
        if state == DefaultDashboard::Empty {
            let hint = if !may_add_remotes && props.has_views {
                tr!(
                    "Open one of your views in the menu under Views to see its data. To see data here, ask an administrator to add a remote or to grant you access to one."
                )
            } else {
                crate::renderer::no_remotes_hint(
                    &self.acl_context,
                    tr!("Add a remote to see data here."),
                )
            };
            return Column::new()
                .class(css::FlexFit)
                .class(css::AlignItems::Center)
                .class(css::JustifyContent::Center)
                .gap(2)
                .with_child(Container::new().with_child(empty_state(
                    "server",
                    tr!("No remotes available"),
                    hint,
                )))
                .with_optional_child(may_add_remotes.then(|| {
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
                        )
                }))
                .with_optional_child(self.add_wizard(ctx))
                .into();
        }

        let may_edit_layout = self.may_edit_layout(ctx);

        let mut status_row = DashboardStatusRow::new(
            self.load_finished_time,
            self.refresh_config
                .refresh_interval
                .unwrap_or(DEFAULT_REFRESH_INTERVAL_S),
            ctx.link().callback(Msg::Reload),
            ctx.link().callback(|_| Msg::ConfigWindow(true)),
        )
        .subscription_notice(props.view.is_some())
        .layout_edit(props.view.is_some().then_some(self.layout_edit))
        .layout_edit_blocked(blocked_reason(
            (!may_edit_layout).then_some("Resource.Modify"),
            None,
        ))
        .on_edit(ctx.link().callback(Msg::Edit));
        if props.view.is_some() {
            let guests = self
                .view_guests
                .data
                .as_deref()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let manage_disabled = bulk_action_disabled_reason(
                &self.acl_context,
                guests,
                BulkGuestAction::Start,
                None,
            );
            let migrate_disabled = bulk_action_disabled_reason(
                &self.acl_context,
                guests,
                BulkGuestAction::Migrate,
                None,
            );
            let bulk_state = view_bulk_state(&self.view_guests, manage_disabled, migrate_disabled);
            status_row = status_row
                .on_bulk_action(ctx.link().callback(|action| Msg::BulkAction(Some(action))))
                .bulk_actions_disabled(bulk_state.disabled)
                .bulk_manage_disabled(bulk_state.manage_disabled)
                .bulk_migrate_disabled(bulk_state.migrate_disabled);
        }

        let mut view = Column::new().class(css::FlexFit).with_child(
            Container::new()
                .padding(4)
                .class("pwt-content-spacer-colors")
                .class("pwt-default-colors")
                .with_child(status_row),
        );
        view.add_optional_child(
            self.template
                .error
                .as_ref()
                .map(|err| error_message(&crate::error_text(err))),
        );
        view.add_optional_child(
            self.update_result
                .error
                .as_ref()
                .map(|err| error_message(&crate::error_text(err))),
        );

        view.add_optional_child(self.template.data.as_ref().map(|template| {
            match &template.layout {
                ViewLayout::Rows { rows } => RowView::new(rows.clone(), {
                    let link = ctx.link().clone();
                    let args = self.render_args.clone();
                    let refresh_config = self.refresh_config.clone();
                    move |widget: &RowWidget| {
                        render_widget(
                            link.clone(),
                            widget,
                            args.clone(),
                            refresh_config.clone(),
                            &acl,
                        )
                    }
                })
                .editing_state(may_edit_layout.then(|| self.editing_state.clone()))
                .on_update_layout(ctx.link().callback(Msg::LayoutUpdate)),
            }
        }));
        // fill remaining space
        view.add_child(
            Container::new()
                .class(css::Flex::Fill)
                .class("pwt-content-spacer"),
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
        view.add_optional_child(self.add_wizard(ctx));

        view.add_optional_child(
            self.subscriptions_dialog
                .then_some(create_subscriptions_dialog(
                    self.render_args.subscriptions.clone(),
                    ctx.link().callback(|_| Msg::ShowSubscriptionsDialog(false)),
                    ctx.link().callback(|_| Msg::ForceSubscriptionUpdate),
                )),
        );
        view.add_optional_child(self.bulk_dialog.as_ref().map(|(action, guests)| {
            BulkActionWindow::new(
                *action,
                guests.clone(),
                ctx.link().callback(|_| Msg::BulkAction(None)),
            )
            .show_remote(true)
            .on_sent(ctx.link().callback(|_| Msg::Reload(true)))
            .on_task(
                ctx.link()
                    .callback(|upid| Msg::ShowTask(Some((upid, None)))),
            )
        }));
        view.add_optional_child(self.shown_task.as_ref().map(|(upid, endtime)| {
            TaskViewer::new(upid.to_string())
                .endtime(*endtime)
                .base_url(format!(
                    "/{}/remotes/{}/tasks",
                    upid.remote_type(),
                    upid.remote()
                ))
                .on_close(ctx.link().callback(|_| Msg::ShowTask(None)))
        }));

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
              \"flex\": 4.0,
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
              \"widget-type\": \"guests\",
              \"guest-type\": \"lxc\"
            }
          ],
          [
            {
              \"flex\": 3.0,
              \"widget-type\": \"nodes\",
              \"remote-type\": \"pbs\"
            },
            {
              \"flex\": 4.0,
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
            },
            {
              \"flex\": 3.0,
              \"widget-type\": \"updates\"
            }
          ]
        ]
      }
    }
";

async fn save_template(
    view: &str,
    template: &ViewTemplate,
    digest: Option<Value>,
) -> Result<(), Error> {
    let mut params = json!({
        "layout": serde_json::to_string(template)?,
    });
    if let Some(digest) = digest {
        params["digest"] = digest;
    }
    http_put(format!("/config/views/{view}"), Some(params)).await
}

async fn load_template(view: Option<AttrValue>) -> Result<(ViewTemplate, Option<Value>), Error> {
    let (view_str, digest) = match view {
        Some(view) => {
            let view = percent_encode_component(view.as_str());
            let config: ApiResponseData<ViewConfig> =
                http_get_full(&format!("/config/views/{view}"), None).await?;
            (config.data.layout, config.attribs.get("digest").cloned())
        }
        None => (String::new(), None),
    };

    let template: ViewTemplate = if view_str.is_empty() {
        serde_json::from_str(DEFAULT_DASHBOARD)?
    } else {
        serde_json::from_str(&view_str)?
    };

    Ok((template, digest))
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
    Panel::new().border(true).with_child(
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

fn extract_nodes(remotes: &mut [RemoteResources]) -> Vec<RemoteResources> {
    remotes
        .iter_mut()
        .map(|remote| RemoteResources {
            remote: remote.remote.clone(),
            error: remote.error.clone(),
            resources: remote
                .resources
                .extract_if(.., |res| res.resource_type() == ResourceType::Node)
                .collect(),
        })
        .collect()
}

fn extract_view_guests(remotes: Vec<RemoteResources>) -> Rc<Vec<GuestEntry>> {
    let guests = remotes
        .into_iter()
        .flat_map(|remote_resources| {
            let remote = remote_resources.remote;
            remote_resources
                .resources
                .into_iter()
                .filter_map(move |guest| {
                    matches!(guest, Resource::PveQemu(_) | Resource::PveLxc(_)).then(|| {
                        GuestEntry {
                            remote: remote.clone(),
                            resource: guest,
                        }
                    })
                })
        })
        .collect();
    Rc::new(guests)
}

#[derive(Debug, PartialEq)]
struct ViewBulkState {
    disabled: Option<String>,
    manage_disabled: Option<String>,
    migrate_disabled: Option<String>,
}

fn view_bulk_state(
    guests: &LoadResult<Rc<Vec<GuestEntry>>, Error>,
    manage_disabled: Option<String>,
    migrate_disabled: Option<String>,
) -> ViewBulkState {
    let Some(list) = guests.data.as_deref() else {
        let disabled = match &guests.error {
            Some(err) => crate::error_text(err),
            None => tr!("Loading guests..."),
        };
        return ViewBulkState {
            disabled: Some(disabled),
            manage_disabled: None,
            migrate_disabled: None,
        };
    };
    if list.is_empty() {
        return ViewBulkState {
            disabled: Some(tr!("No guests in this view")),
            manage_disabled: None,
            migrate_disabled: None,
        };
    }
    if manage_disabled.is_some() && migrate_disabled.is_some() {
        return ViewBulkState {
            disabled: manage_disabled,
            manage_disabled: None,
            migrate_disabled: None,
        };
    }
    ViewBulkState {
        disabled: None,
        manage_disabled,
        migrate_disabled,
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use anyhow::Error;

    use pdm_api_types::resource::{
        AsResourceView, PveLxcResource, PveNodeResource, PveQemuResource, RemoteResources,
        Resource, ResourcesStatus,
    };
    use pdm_api_types::views::ViewTemplate;

    use super::{
        DEFAULT_DASHBOARD, DefaultDashboard, EditingMessage, LayoutEditState, RemoteAccess,
        ViewBulkState, default_dashboard, extract_view_guests, is_forbidden, view_bulk_state,
    };
    use crate::LoadResult;
    use crate::guests::GuestEntry;

    #[test]
    fn default_dashboard_state() {
        use DefaultDashboard::*;
        use RemoteAccess::*;

        let status = |remotes, failed_remotes| ResourcesStatus {
            remotes,
            failed_remotes,
            ..Default::default()
        };
        let state = |access, result: Option<Result<ResourcesStatus, Error>>| {
            let mut status = LoadResult::new();
            if let Some(result) = result {
                status.update(result);
            }
            default_dashboard(access, &status)
        };

        // nothing loaded yet
        assert_eq!(state(Yes, None), Widgets);
        assert_eq!(state(No, None), Empty);
        assert_eq!(state(Unknown, None), Loading);

        // no remote to show
        assert_eq!(state(Yes, Some(Ok(status(0, 0)))), Empty);
        assert_eq!(state(Unknown, Some(Ok(status(0, 0)))), Loading);

        // remotes, including failed ones, or a load error
        for access in [Yes, Unknown] {
            assert_eq!(state(access, Some(Ok(status(1, 0)))), Widgets);
            assert_eq!(state(access, Some(Ok(status(0, 1)))), Widgets);
            assert_eq!(state(access, Some(Err(Error::msg("failed")))), Widgets);
        }
        assert_eq!(state(No, Some(Ok(status(1, 0)))), Empty);
    }

    #[test]
    fn default_layout_is_valid() {
        let template: ViewTemplate = serde_json::from_str(DEFAULT_DASHBOARD).unwrap();
        assert!(!template.layout.has_unknown_widgets());
    }

    #[test]
    fn refusal_for_lack_of_privileges() {
        let api_error =
            |status| Error::from(proxmox_client::Error::Api(status, "no access".to_string()));
        assert!(is_forbidden(&api_error(http::StatusCode::FORBIDDEN)));
        assert!(!is_forbidden(&api_error(
            http::StatusCode::INTERNAL_SERVER_ERROR
        )));
        assert!(!is_forbidden(&Error::msg("connection refused")));
    }

    #[test]
    fn layout_edit_transitions() {
        use EditingMessage::*;
        use LayoutEditState::*;

        assert_eq!(Idle.on_edit(Start), Some(Loading));
        assert_eq!(Editing.on_edit(Finish), Some(Saving));
        assert_eq!(Editing.on_edit(Cancel), Some(Idle));

        // a new session cannot start before the previous one is loaded or saved, so a late
        // result cannot replace or cancel it
        for state in [Loading, Editing, Saving] {
            assert_eq!(state.on_edit(Start), None);
        }
        for state in [Idle, Loading, Saving] {
            assert_eq!(state.on_edit(Finish), None);
            assert_eq!(state.on_edit(Cancel), None);
        }
    }

    #[test]
    fn view_bulk_availability() {
        let mut remotes = vec![
            RemoteResources {
                remote: "r1".into(),
                resources: vec![
                    Resource::PveNode(PveNodeResource {
                        cgroup_mode: 0,
                        cpu: 0.0,
                        maxcpu: 1.0,
                        id: "remote/r1/node/n1".into(),
                        maxmem: 0,
                        mem: 0,
                        node: "n1".into(),
                        uptime: 0,
                        status: "online".into(),
                        level: String::new(),
                        ha_state: None,
                    }),
                    Resource::PveQemu(PveQemuResource {
                        cpu: 0.0,
                        maxcpu: 1.0,
                        disk: 0,
                        maxdisk: 0,
                        ha_state: None,
                        id: "remote/r1/guest/100".into(),
                        lock: None,
                        maxmem: 0,
                        mem: 0,
                        name: "vm-100".into(),
                        node: "n1".into(),
                        pool: String::new(),
                        status: "stopped".into(),
                        tags: Vec::new(),
                        template: false,
                        uptime: 0,
                        vmid: 100,
                    }),
                ],
                error: None,
            },
            RemoteResources {
                remote: "r2".into(),
                resources: vec![Resource::PveLxc(PveLxcResource {
                    cpu: 0.0,
                    maxcpu: 1.0,
                    disk: 0,
                    maxdisk: 0,
                    ha_state: None,
                    id: "remote/r2/guest/200".into(),
                    lock: None,
                    maxmem: 0,
                    mem: 0,
                    name: "ct-200".into(),
                    node: "n2".into(),
                    pool: String::new(),
                    status: "running".into(),
                    tags: Vec::new(),
                    template: false,
                    uptime: 0,
                    vmid: 200,
                })],
                error: None,
            },
        ];
        let nodes = super::extract_nodes(&mut remotes);
        assert_eq!(nodes[0].resources.len(), 1);
        assert_eq!(nodes[0].resources[0].name(), "n1");
        assert!(nodes[1].resources.is_empty());
        let guests = extract_view_guests(remotes);
        assert_eq!(guests.len(), 2);
        assert_eq!(guests[0].remote, "r1");
        assert_eq!(guests[0].resource.as_resource_view().vmid(), Some(100));
        assert_eq!(guests[1].remote, "r2");
        assert_eq!(guests[1].resource.as_resource_view().vmid(), Some(200));

        let mut load: LoadResult<Rc<Vec<GuestEntry>>, Error> = LoadResult::new();
        assert_eq!(
            view_bulk_state(&load, None, None).disabled.as_deref(),
            Some("Loading guests...")
        );

        load.update(Err(Error::msg("boom")));
        assert_eq!(
            view_bulk_state(&load, None, None).disabled.as_deref(),
            Some("boom")
        );

        load.update(Ok(Rc::new(Vec::new())));
        assert_eq!(
            view_bulk_state(&load, None, None).disabled.as_deref(),
            Some("No guests in this view")
        );

        load.update(Ok(guests));
        assert_eq!(
            view_bulk_state(
                &load,
                Some("Requires the Resource.Manage privilege".into()),
                Some("Requires the Resource.Migrate privilege".into()),
            ),
            ViewBulkState {
                disabled: Some("Requires the Resource.Manage privilege".into()),
                manage_disabled: None,
                migrate_disabled: None,
            }
        );
        assert_eq!(
            view_bulk_state(&load, Some("No guests available".into()), None),
            ViewBulkState {
                disabled: None,
                manage_disabled: Some("No guests available".into()),
                migrate_disabled: None,
            }
        );
        assert_eq!(
            view_bulk_state(
                &load,
                None,
                Some("Requires the Resource.Migrate privilege".into())
            ),
            ViewBulkState {
                disabled: None,
                manage_disabled: None,
                migrate_disabled: Some("Requires the Resource.Migrate privilege".into()),
            }
        );
        assert_eq!(
            view_bulk_state(&load, None, None),
            ViewBulkState {
                disabled: None,
                manage_disabled: None,
                migrate_disabled: None,
            }
        );
    }
}
