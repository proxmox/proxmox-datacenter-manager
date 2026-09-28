use std::cell::{OnceCell, RefCell};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::Hash;
use std::rc::Rc;

use anyhow::Error;
use geojson::GeoJson;
use serde::Deserialize;
use serde_json::json;
use yew::html::Scope;
use yew::virtual_dom::{VComp, VNode};

use proxmox_yew_comp::percent_encoding::percent_encode_component;
use proxmox_yew_comp::{Status, TaskViewer, http_get};
use pwt::css;
use pwt::prelude::*;
use pwt::state::{Loader, SharedState, SharedStateObserver};
use pwt::widget::canvas::Group;
use pwt::widget::charts::{
    Location, MapConnection, MapPointData, PointsRenderArgs, WorldMap, WorldPoint,
    render_point_default, render_point_ping, render_point_shares, render_tooltip_default,
};
use pwt::widget::container::span;
use pwt::widget::menu::{Menu, MenuButton, MenuEntry, MenuItem};
use pwt::widget::{ActionIcon, Column, Container, Fa, Panel, Row, Tooltip, error_message};
use pwt_macros::{builder, widget};

use crate::dashboard::loading_column;
use crate::{LoadResult, RemoteList, navigate_to};

use pdm_api_types::CachedLocationInfo;
use pdm_api_types::Location as RemoteLocation;
use pdm_api_types::remotes::{Remote, RemoteType};
use pdm_api_types::resource::{RemoteInfo, RemoteStatus, ResourcesStatus};
use pdm_api_types::{RemoteUpid, TaskListItem};

/// A running migration of a guest, as found in the log of its task.
#[derive(Clone, PartialEq, Debug)]
pub struct RunningMigration {
    /// The UPID of the task of the migration.
    upid: String,
    /// The remote the guest is migrated away from.
    remote: String,
    /// The node the guest is migrated away from.
    node: String,
    /// The migrated guest as named by the task log, for example `VM 100`.
    guest: String,
    /// The node the guest is migrated to.
    target_node: String,
    /// The address the source node uses to reach the target node.
    target_host: String,
}

/// What is known about the migration of a running task.
#[derive(Clone, PartialEq, Debug)]
pub enum MigrationLookup {
    /// The log of the task is being read.
    Pending,
    /// The log names the target, which never changes, so the log is not read again.
    Found(RunningMigration),
    /// The user may not read the log, so it is not read again.
    Refused,
}

/// Remembers the migrations of the running tasks by their UPID.
pub type RunningMigrationCache = Rc<RefCell<HashMap<String, MigrationLookup>>>;

#[derive(Deserialize)]
struct TaskLogLine {
    t: String,
}

/// Extracts the guest, the target node and its address from a line of a migration task log,
/// for example:
///
/// `starting migration of VM 100 to node 'pve2' (192.0.2.2)`
fn parse_migration_target(line: &str) -> Option<(&str, &str, &str)> {
    let (_, rest) = line.split_once("starting migration of ")?;
    let (guest, rest) = rest.split_once(" to node '")?;
    let (node, rest) = rest.split_once("' (")?;
    let host = rest.trim_end().strip_suffix(')')?;
    Some((guest, node, host))
}

/// Reads the migration of a task from its log.
///
/// Returns `None` if the log does not name the target yet.
async fn load_running_migration(task: &TaskListItem) -> Result<Option<RunningMigration>, Error> {
    let upid: RemoteUpid = task.upid.parse()?;
    let url = format!(
        "/pve/remotes/{}/tasks/{}/log",
        percent_encode_component(upid.remote()),
        percent_encode_component(&task.upid),
    );
    // the target is logged right at the start, so the first lines are enough
    let lines: Vec<TaskLogLine> = http_get(url, None).await?;
    let Some((guest, target_node, target_host)) = lines
        .iter()
        .find_map(|line| parse_migration_target(&line.t))
    else {
        return Ok(None);
    };

    Ok(Some(RunningMigration {
        upid: task.upid.clone(),
        remote: upid.remote().to_string(),
        node: task.node.clone(),
        guest: guest.to_string(),
        target_node: target_node.to_string(),
        target_host: target_host.to_string(),
    }))
}

/// Forgets the tasks that are not running anymore, and returns the ones whose log has to be read.
///
/// These are marked as pending, so that a slow read is not started again while it runs. A pending
/// read is kept until it finishes, also if its task is not listed, for example after switching to
/// another view and back. Otherwise a second read could start, and the first one would apply its
/// result to the entry of the second one.
fn start_lookups(
    cache: &mut HashMap<String, MigrationLookup>,
    tasks: &[TaskListItem],
) -> Vec<TaskListItem> {
    cache.retain(|upid, lookup| {
        *lookup == MigrationLookup::Pending || tasks.iter().any(|task| &task.upid == upid)
    });
    tasks
        .iter()
        .filter(|task| {
            let new = !cache.contains_key(&task.upid);
            if new {
                cache.insert(task.upid.clone(), MigrationLookup::Pending);
            }
            new
        })
        .cloned()
        .collect()
}

/// Remembers the result of reading the log of a task.
///
/// A task that does not name its target yet, or whose log could not be read for another reason
/// than missing privileges, is tried again with the next load.
fn finish_lookup(
    cache: &mut HashMap<String, MigrationLookup>,
    upid: &str,
    result: Result<Option<RunningMigration>, Error>,
) {
    // the task finished in the meantime
    let Some(lookup) = cache.get_mut(upid) else {
        return;
    };
    match result {
        Ok(Some(migration)) => *lookup = MigrationLookup::Found(migration),
        Err(err) if super::view::is_forbidden(&err) => *lookup = MigrationLookup::Refused,
        Ok(None) | Err(_) => {
            cache.remove(upid);
        }
    }
}

/// Loads the running guest migrations from the task list and the logs of the tasks.
///
/// The logs are read in the background, so that a slow remote does not hold up the others. A
/// migration shows up with the first load after its target was found.
pub async fn load_running_migrations(
    view: Option<AttrValue>,
    cache: RunningMigrationCache,
) -> Result<Vec<RunningMigration>, Error> {
    let mut params = json!({
        "running": true,
        "typefilter": "migrate",
        "limit": 0,
    });
    if let Some(view) = view {
        params["view"] = view.to_string().into();
    }
    let mut tasks: Vec<TaskListItem> = http_get("/remotes/tasks/list", Some(params)).await?;
    tasks.retain(|task| matches!(task.worker_type.as_str(), "qmigrate" | "vzmigrate"));

    let new_tasks = start_lookups(&mut cache.borrow_mut(), &tasks);
    for task in new_tasks {
        let cache = cache.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let result = load_running_migration(&task).await;
            finish_lookup(&mut cache.borrow_mut(), &task.upid, result);
        });
    }

    let cache = cache.borrow();
    Ok(tasks
        .iter()
        .filter_map(|task| match cache.get(&task.upid) {
            Some(MigrationLookup::Found(migration)) => Some(migration.clone()),
            _ => None,
        })
        .collect())
}

/// Returns the address of a node without its port and without the brackets of an IPv6 address.
fn host_of(hostname: &str) -> &str {
    let host = match hostname.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && (!host.contains(':') || host.ends_with(']')) =>
        {
            host
        }
        _ => hostname,
    };
    host.trim_start_matches('[').trim_end_matches(']')
}

/// Returns the remote a migration goes to.
///
/// A migration to another remote logs the address of the endpoint it connects to, which is the
/// only hint to the target remote. Migrations inside of a cluster log an address too, so the
/// source remote is never a candidate. The log has no port, so remotes that only differ in it,
/// for example behind the same gateway, cannot be told apart and none is returned.
fn find_target_remote<'a>(remotes: &'a [Remote], migration: &RunningMigration) -> Option<&'a str> {
    let mut candidates = remotes
        .iter()
        .filter(|remote| remote.ty == RemoteType::Pve && remote.id != migration.remote)
        .filter(|remote| {
            remote.nodes.iter().any(|node| {
                host_of(&node.hostname).eq_ignore_ascii_case(host_of(&migration.target_host))
            })
        });
    match (candidates.next(), candidates.next()) {
        (Some(remote), None) => Some(remote.id.as_str()),
        _ => None,
    }
}

/// Returns the index of the point of a node.
///
/// A node without a known location still belongs to its remote, so fall back to any point of the
/// remote.
fn find_point(points: &[WorldPoint<PoiInfo>], remote: &str, node: &str) -> Option<usize> {
    let points_of_remote = || {
        points
            .iter()
            .enumerate()
            .filter(|(_, point)| point.data.remote.name == remote)
    };
    points_of_remote()
        .find(|(_, point)| point.data.nodes.iter().any(|n| n == node))
        .or_else(|| points_of_remote().next())
        .map(|(index, _)| index)
}

/// Returns the indices of the points a migration goes from and to, and the remote it goes to.
fn migration_route<'a>(
    remotes: &'a [Remote],
    points: &[WorldPoint<PoiInfo>],
    migration: &RunningMigration,
) -> Option<(usize, usize, &'a str)> {
    let target_remote = find_target_remote(remotes, migration)?;
    let from = find_point(points, &migration.remote, &migration.node)?;
    let to = find_point(points, target_remote, &migration.target_node)?;
    Some((from, to, target_remote))
}

#[widget(comp=DashboardMapComp, @element)]
#[builder]
#[derive(Properties, PartialEq, Clone)]
pub struct DashboardMap {
    status: SharedState<LoadResult<ResourcesStatus, Error>>,
    locations: SharedState<LoadResult<HashMap<String, CachedLocationInfo>, Error>>,
    migrations: SharedState<LoadResult<Vec<RunningMigration>, Error>>,
}

impl DashboardMap {
    pub fn new(
        status: SharedState<LoadResult<ResourcesStatus, Error>>,
        locations: SharedState<LoadResult<HashMap<String, CachedLocationInfo>, Error>>,
        migrations: SharedState<LoadResult<Vec<RunningMigration>, Error>>,
    ) -> Self {
        yew::props!(Self {
            status,
            locations,
            migrations,
        })
    }
}

pub enum Msg {
    MapLoaded,
    DataChanged,
    MigrationsChanged,
    RemoteListChanged(RemoteList),
    /// Shows the task with the given UPID, or closes it.
    ShowTask(Option<String>),
}

thread_local! {
    // The world map is big and never changes, so keep it once it is loaded and parsed. Maps that
    // are created before the first one finished still load it themselves.
    static WORLD_MAP: OnceCell<Rc<GeoJson>> = const { OnceCell::new() };
}

pub struct DashboardMapComp {
    loader: Loader<GeoJson>,
    points: Vec<WorldPoint<PoiInfo>>,
    // the connections of the migrations with the UPID of their task
    migrations: Vec<(String, MapConnection)>,
    shown_task: Option<String>,
    _status_observer: SharedStateObserver<LoadResult<ResourcesStatus, Error>>,
    _location_observer: SharedStateObserver<LoadResult<HashMap<String, CachedLocationInfo>, Error>>,
    _migration_observer: SharedStateObserver<LoadResult<Vec<RunningMigration>, Error>>,
    remote_list: RemoteList,
    _remote_list_handle: Option<ContextHandle<RemoteList>>,
}

#[derive(PartialEq, Debug)]
struct UniqueRemoteLocation(RemoteLocation, String);

// lat/long can't be NaN since the config format limits to valid values, so this is ok
impl Eq for UniqueRemoteLocation {}

impl Hash for UniqueRemoteLocation {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.name.hash(state);
        self.1.hash(state);
        self.0.latitude.to_bits().hash(state);
        self.0.longitude.to_bits().hash(state);
    }
}

impl DashboardMapComp {
    fn calculate_points(ctx: &Context<Self>) -> Vec<WorldPoint<PoiInfo>> {
        let read_guard = ctx.props().status.read();

        let mut info_map = HashMap::new();
        if let Some(data) = &read_guard.data {
            for remote in &data.remote_list {
                info_map.insert(remote.name.clone(), remote);
            }
        };

        let mut unique_locations: HashMap<UniqueRemoteLocation, Vec<String>> = HashMap::new();
        let location_guard = ctx.props().locations.read();

        if let Some(locations) = &location_guard.data {
            for (remote, remote_location) in locations {
                for (nodename, node_location) in &remote_location.node_locations {
                    let unique_location = unique_locations
                        .entry(UniqueRemoteLocation(node_location.clone(), remote.clone()))
                        .or_default();

                    unique_location.push(nodename.clone());
                }
            }
        }

        let mut points = unique_locations
            .into_iter()
            .map(|(point, members)| {
                let UniqueRemoteLocation(location, remote) = point;

                let data = match info_map.get(&remote) {
                    Some(&info) => info.clone(),
                    None => RemoteInfo {
                        name: remote,
                        ty: RemoteType::Pve,
                        messages: Vec::new(),
                        status: RemoteStatus::Unknown,
                    },
                };
                let data = PoiInfo::new(data, members, location.name);
                WorldPoint {
                    location: Location::new(location.longitude, location.latitude),
                    data,
                }
            })
            .collect::<Vec<_>>();

        // The order of the hash map above is arbitrary and can differ each time the points are
        // calculated, and locations of one remote with the same name, or none, share a title. So
        // sort by place too: the map keeps its info card and tooltip on a point by its index, and a
        // node without a location falls back to the first point of its remote.
        points.sort_by_cached_key(|point| {
            let location = point.location;
            (
                point.data.render_title(),
                location.longitude.to_bits(),
                location.latitude.to_bits(),
            )
        });
        points
    }

    fn calculate_migrations(&self, ctx: &Context<Self>) -> Vec<(String, MapConnection)> {
        let read_guard = ctx.props().migrations.read();
        let Some(migrations) = &read_guard.data else {
            return Vec::new();
        };

        migrations
            .iter()
            .filter_map(|migration| {
                let (from, to, target_remote) =
                    migration_route(&self.remote_list, &self.points, migration)?;
                let tooltip = Row::new()
                    .gap(2)
                    .class(css::AlignItems::Center)
                    .with_child(span(&migration.guest))
                    .with_child(span(format!("{}/{}", migration.remote, migration.node)))
                    .with_child(Fa::new("long-arrow-right"))
                    .with_child(span(format!("{target_remote}/{}", migration.target_node)));
                let connection = MapConnection::new(from, to)
                    .label(tr!("Migration"))
                    .tooltip(tooltip);
                Some((migration.upid.clone(), connection))
            })
            .collect()
    }

    /// A summary of what the map shows, where each part opens a list of its remotes or migrations.
    ///
    /// Returns `None` if there is nothing on the map.
    fn render_status(&self, ctx: &Context<Self>) -> Option<Html> {
        // a remote can be at several points
        let remotes: BTreeMap<&str, &RemoteStatus> = self
            .points
            .iter()
            .map(|point| (point.data.remote.name.as_str(), &point.data.remote.status))
            .collect();
        if remotes.is_empty() {
            return None;
        }

        let remote_item = |link: &Scope<Self>, remote: &str, status: &RemoteStatus| {
            let link = link.clone();
            let name = remote.to_string();
            let status = match status {
                RemoteStatus::Good => Status::Success,
                RemoteStatus::Warning => Status::Warning,
                RemoteStatus::Error => Status::Error,
                RemoteStatus::Unknown => Status::Unknown,
            };
            MenuItem::new(remote.to_string())
                .icon_class(classes!("fa", Classes::from(status)))
                .on_select(move |_| navigate_to(&link, &name, None))
        };
        // all remotes, or only the ones with the given status
        let remote_part =
            |icon: Option<Status>, only: Option<RemoteStatus>, text: fn(usize) -> String| {
                let items: Vec<MenuEntry> = remotes
                    .iter()
                    .filter(|(_, status)| only.as_ref().is_none_or(|only| **status == only))
                    .map(|(remote, status)| remote_item(ctx.link(), remote, status).into())
                    .collect();
                let mut button = MenuButton::new(text(items.len()));
                if let Some(icon) = icon {
                    button.set_icon_class(classes!("fa", Classes::from(icon)));
                }
                (!items.is_empty()).then(|| button.menu(Menu::new().items(items)))
            };

        // opens the task of the migration
        let migrations: Vec<MenuEntry> = self
            .migrations
            .iter()
            .filter_map(|(upid, connection)| {
                let link = ctx.link().clone();
                let upid = upid.clone();
                let item = MenuItem::new(connection.tooltip.clone()?)
                    .on_select(move |_| link.send_message(Msg::ShowTask(Some(upid.clone()))));
                Some(item.into())
            })
            .collect();
        let migration_count = migrations.len();
        let migration_part = (migration_count > 0).then(|| {
            MenuButton::new(tr!(
                "1 Migration" | "{0} Migrations" % migration_count,
                migration_count
            ))
            .icon_class("fa fa-exchange")
            .menu(Menu::new().items(migrations))
        });

        let status = Row::new()
            .with_optional_child(remote_part(None, None, |count| {
                tr!("1 Remote" | "{0} Remotes" % count, count)
            }))
            .with_optional_child(remote_part(
                Some(Status::Error),
                Some(RemoteStatus::Error),
                |count| tr!("1 Error" | "{0} Errors" % count, count),
            ))
            .with_optional_child(remote_part(
                Some(Status::Warning),
                Some(RemoteStatus::Warning),
                |count| tr!("1 Warning" | "{0} Warnings" % count, count),
            ))
            .with_optional_child(migration_part);
        Some(status.into())
    }

    fn update_data(&mut self, ctx: &Context<Self>) {
        self.points = Self::calculate_points(ctx);
        self.migrations = self.calculate_migrations(ctx);
    }
}

impl yew::Component for DashboardMapComp {
    type Message = Msg;
    type Properties = DashboardMap;

    fn create(ctx: &Context<Self>) -> Self {
        let loader = Loader::new()
            .loader((
                |url: AttrValue| async move {
                    let json = gloo_net::http::Request::get(&url).send().await?;
                    let geo_json = GeoJson::from_json_value(json.json().await?)?;
                    Ok(geo_json)
                },
                "/geojson/world-map.json",
            ))
            .on_change(ctx.link().callback(|_| Msg::MapLoaded));
        match WORLD_MAP.with(|cache| cache.get().cloned()) {
            Some(world_map) => loader.write().data = Some(Ok(world_map)),
            None => loader.load(),
        }

        let _status_observer = ctx
            .props()
            .status
            .add_listener(ctx.link().callback(|_| Msg::DataChanged));

        let _location_observer = ctx
            .props()
            .locations
            .add_listener(ctx.link().callback(|_| Msg::DataChanged));

        let _migration_observer = ctx
            .props()
            .migrations
            .add_listener(ctx.link().callback(|_| Msg::MigrationsChanged));

        let (remote_list, _remote_list_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::RemoteListChanged))
            .unzip();

        let mut this = Self {
            loader,
            points: Vec::new(),
            migrations: Vec::new(),
            shown_task: None,
            _status_observer,
            _location_observer,
            _migration_observer,
            remote_list: remote_list.unwrap_or_default(),
            _remote_list_handle,
        };
        this.update_data(ctx);
        this
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::MapLoaded => {
                if let Some(Ok(world_map)) = &self.loader.read().data {
                    // already set if another map loaded it in the meantime
                    let _ = WORLD_MAP.with(|cache| cache.set(Rc::clone(world_map)));
                }
            }
            Msg::DataChanged => self.update_data(ctx),
            Msg::MigrationsChanged => {
                // they are loaded far more often than they change
                let migrations = self.calculate_migrations(ctx);
                if migrations == self.migrations {
                    return false;
                }
                self.migrations = migrations;
            }
            Msg::RemoteListChanged(remote_list) => {
                self.remote_list = remote_list;
                self.update_data(ctx);
            }
            Msg::ShowTask(upid) => self.shown_task = upid,
        }
        true
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let props = ctx.props();
        let loader = self.loader.read();

        let geojson = match &loader.data {
            Some(Ok(geojson)) => Rc::clone(geojson),
            Some(Err(err)) => return error_message(&crate::error_text(err)).into(),
            _ => return loading_column().into(),
        };

        let mut map = WorldMap::new(geojson)
            .with_std_props(&props.std_props)
            .listeners(&props.listeners)
            .max_zoom_level(100.0)
            .show_night(true)
            .state_id("PdmWorldMap")
            .show_labels(true)
            .points(self.points.clone())
            .connections(
                self.migrations
                    .iter()
                    .map(|(_, connection)| connection.clone())
                    .collect::<Vec<_>>(),
            );
        if let Some(status) = self.render_status(ctx) {
            map.set_status(status);
        } else if !props.locations.read().has_data() {
            // the map itself is ready, only its points are still missing
            let loading: Html = Row::new()
                .padding(2)
                .gap(2)
                .class(css::AlignItems::Center)
                .with_child(Container::from_tag("i").class("pwt-loading-icon"))
                .with_child(tr!("Loading locations..."))
                .into();
            map.set_status(loading);
        }

        let task = self.shown_task.as_ref().and_then(|upid| {
            let remote_upid: RemoteUpid = upid.parse().ok()?;
            let base_url = format!(
                "/{}/remotes/{}/tasks",
                remote_upid.remote_type(),
                remote_upid.remote()
            );
            let link = ctx.link().clone();
            Some(
                TaskViewer::new(upid.clone())
                    .base_url(base_url)
                    .on_close(move |_| link.send_message(Msg::ShowTask(None))),
            )
        });
        html! {<>{map}{task}</>}
    }
}

#[derive(Clone, PartialEq, Properties)]
struct PoiInfo {
    name: Option<String>,
    remote: RemoteInfo,
    nodes: Vec<String>,
}

impl std::ops::Deref for PoiInfo {
    type Target = RemoteInfo;

    fn deref(&self) -> &Self::Target {
        &self.remote
    }
}

impl PoiInfo {
    /// The name of the location, or of the remote if the location has none.
    fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.remote.name)
    }

    fn new(remote: RemoteInfo, nodes: Vec<String>, name: Option<String>) -> Self {
        yew::props!(Self {
            name,
            remote,
            nodes,
        })
    }
}

impl From<PoiInfo> for VNode {
    fn from(val: PoiInfo) -> Self {
        let comp = VComp::new::<PoiInfoComp>(Rc::new(val), None);
        VNode::from(comp)
    }
}

struct PoiInfoComp {}

impl Component for PoiInfoComp {
    type Message = ();
    type Properties = PoiInfo;

    fn create(_ctx: &Context<Self>) -> Self {
        Self {}
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let props = ctx.props();

        let link = ctx.link().clone();
        let remote_name = props.remote.name.clone();
        let (status, status_icon) = match props.remote.status {
            RemoteStatus::Good => (tr!("Good"), Fa::from(Status::Success)),
            RemoteStatus::Warning => (tr!("Warning"), Fa::from(Status::Warning)),
            RemoteStatus::Error => (tr!("Error"), Fa::from(Status::Error)),
            RemoteStatus::Unknown => (tr!("Unknown"), Fa::from(Status::Unknown)),
        };
        let mut nodes = props.nodes.clone();
        nodes.sort();
        let (node_count, node_hint) =
            match (props.remote.ty, nodes.len()) {
                (RemoteType::Pve, x) if x > 0 => (
                    Some(span(tr!("1 Node" | "{0} Nodes" % x, x))),
                    Some(Tooltip::new(Fa::new("info-circle")).rich_tip(
                        Column::new().children(nodes.into_iter().map(|n| span(n).into())),
                    )),
                ),
                _ => (None, None),
            };

        let extra_row = match (node_count, props.name.as_ref()) {
            (None, None) => None,
            (node_count, name) => Some(
                Row::new()
                    .padding_start(1)
                    .padding_end(4)
                    .gap(1)
                    .class(css::FontStyle::BodySmall)
                    .class(css::AlignItems::Center)
                    .with_optional_child(name.map(span))
                    .with_flex_spacer()
                    .with_optional_child(node_count)
                    .with_optional_child(node_hint),
            ),
        };
        Column::new()
            .width(300)
            .max_height(300)
            .class(css::JustifyContent::Stretch)
            .padding(1)
            .with_child(
                Row::new()
                    .gap(1)
                    .class(css::AlignItems::Center)
                    .with_child(status_icon)
                    .with_child(span(&status))
                    .with_flex_spacer()
                    .with_child(span(&props.remote.name))
                    .with_child(
                        ActionIcon::new("fa fa-chevron-right")
                            .on_activate(move |_| navigate_to(&link, &remote_name, None)),
                    ),
            )
            .with_optional_child(extra_row)
            .with_optional_child(
                (!props.remote.messages.is_empty()).then_some(
                    Column::new()
                        .padding_top(2)
                        .children(props.remote.messages.iter().map(|err| {
                            span(err)
                                .padding_bottom(1)
                                .class(css::Overflow::Auto)
                                .into()
                        })),
                ),
            )
            .into()
    }
}

impl MapPointData for PoiInfo {
    fn render_title(&self) -> AttrValue {
        match &self.name {
            Some(name) => format!("{} - {name}", self.remote.name).into(),
            None => self.remote.name.clone().into(),
        }
    }

    fn render_point(args: &PointsRenderArgs<Self>) -> Group {
        // worst first
        let mut shares = [
            (RemoteStatus::Error, 0, "error"),
            (RemoteStatus::Warning, 0, "warning"),
            (RemoteStatus::Unknown, 0, "primary"),
            (RemoteStatus::Good, 0, "success"),
        ];
        // a remote with several locations in the cluster still counts once
        let mut remotes = HashSet::new();
        for poi in args.points {
            if !remotes.insert(&poi.data.remote.name) {
                continue;
            }
            if let Some(share) = shares.iter_mut().find(|share| share.0 == poi.data.status) {
                share.1 += 1;
            }
        }
        let shares: Vec<_> = shares.into_iter().filter(|share| share.1 > 0).collect();
        let Some((worst, _, worst_color)) = shares.first() else {
            return render_point_default(args);
        };
        let color = |name: &str| format!("var(--pwt-color-{name})");

        let mut args = args.clone();
        // animate the not yet loaded remotes
        args.selected |= *worst == RemoteStatus::Unknown;
        let mut point =
            render_point_default(&args).style("--pwt-map-location-color", color(worst_color));
        // a ring shows how many remotes are in which state if they differ
        if shares.len() > 1 {
            let shares: Vec<(usize, AttrValue)> = shares
                .iter()
                .map(|(_, count, name)| (*count, color(name).into()))
                .collect();
            point.add_child(render_point_shares(&args, &shares));
        }
        if matches!(worst, RemoteStatus::Error | RemoteStatus::Warning) {
            point.add_child(render_point_ping(&args));
        }
        point
    }

    fn render_label(args: &PointsRenderArgs<Self>) -> Option<AttrValue> {
        // only if all remotes of the point agree on it
        let label = args.points.first()?.data.label();
        args.points
            .iter()
            .all(|point| point.data.label() == label)
            .then(|| label.to_string().into())
    }

    fn render_info(args: &PointsRenderArgs<Self>) -> Html {
        let mut points = args.points.to_vec();
        points.sort_by_cached_key(|point| point.data.render_title());
        Column::new()
            // keep the card from overflowing the viewport when a cluster holds many remotes
            .max_height(400)
            .class(css::Overflow::Auto)
            .children(
                points
                    .iter()
                    // insert a separator in between
                    .flat_map(|&point| {
                        [Container::from_tag("hr").into(), point.data.clone().into()]
                    })
                    .skip(1),
            )
            .into()
    }

    fn render_tooltip(args: &PointsRenderArgs<Self>) -> Html {
        let mut seen = HashSet::new();
        let mut unique_remotes = args
            .points
            .iter()
            .cloned()
            .filter(|point| {
                let title = point.data.render_title();
                seen.insert(title)
            })
            .collect::<Vec<_>>();
        unique_remotes.sort_by_cached_key(|point| point.data.render_title());

        let mut new_args = args.clone();
        new_args.points = &unique_remotes;

        render_tooltip_default(&new_args)
    }
}

/// Creates a dashboard panel with a world map
pub fn create_map_panel(
    status: SharedState<LoadResult<ResourcesStatus, Error>>,
    locations: SharedState<LoadResult<HashMap<String, CachedLocationInfo>, Error>>,
    migrations: SharedState<LoadResult<Vec<RunningMigration>, Error>>,
) -> Panel {
    Panel::new()
        .with_child(
            DashboardMap::new(status.clone(), locations.clone(), migrations.clone()).flex(1.0),
        )
        .with_optional_child(status.read().error.as_ref().map(|err| {
            error_message(&tr!(
                "Could not load the status of the remotes: {0}",
                crate::error_text(err)
            ))
        }))
        .with_optional_child(locations.read().error.as_ref().map(|err| {
            error_message(&tr!(
                "Could not load the locations of the remotes: {0}",
                crate::error_text(err)
            ))
        }))
        .with_optional_child(migrations.read().error.as_ref().map(|err| {
            error_message(&tr!(
                "Could not load the running migrations: {0}",
                crate::error_text(err)
            ))
        }))
}

#[cfg(test)]
mod test {
    use std::collections::HashMap;

    use anyhow::Error;

    use pdm_api_types::TaskListItem;

    use pdm_api_types::remotes::{Remote, RemoteType};
    use pdm_api_types::resource::{RemoteInfo, RemoteStatus};
    use pwt::widget::charts::{Location, WorldPoint};

    use super::{
        MigrationLookup, PoiInfo, RunningMigration, finish_lookup, host_of, migration_route,
        parse_migration_target, start_lookups,
    };

    fn remote(id: &str, hostnames: &[&str]) -> Remote {
        let nodes: Vec<String> = hostnames
            .iter()
            .map(|hostname| format!("hostname={hostname}"))
            .collect();
        serde_json::from_value(serde_json::json!({
            "type": "pve",
            "id": id,
            "nodes": nodes,
            "authid": "root@pam",
            "token": "secret",
        }))
        .unwrap()
    }

    fn point(remote: &str, nodes: &[&str]) -> WorldPoint<PoiInfo> {
        let info = RemoteInfo {
            name: remote.to_string(),
            ty: RemoteType::Pve,
            messages: Vec::new(),
            status: RemoteStatus::Good,
        };
        let nodes = nodes.iter().map(|node| node.to_string()).collect();
        WorldPoint {
            location: Location::new(0.0, 0.0),
            data: PoiInfo::new(info, nodes, None),
        }
    }

    fn migration(target_node: &str, target_host: &str) -> RunningMigration {
        RunningMigration {
            upid: "UPID:a!pve1".to_string(),
            remote: "a".to_string(),
            node: "a1".to_string(),
            guest: "VM 100".to_string(),
            target_node: target_node.to_string(),
            target_host: target_host.to_string(),
        }
    }

    #[test]
    fn test_migration_route() {
        let remotes = [
            remote("a", &["192.0.2.1"]),
            remote("b", &["192.0.2.2:8006", "PVE-B2.example.com"]),
        ];
        let points = [
            point("a", &["a1"]),
            point("b", &["b1"]),
            point("b", &["b2"]),
        ];
        let route = |target_node, target_host| {
            migration_route(&remotes, &points, &migration(target_node, target_host))
        };

        // the point of the logged node, not the first one of its remote
        assert_eq!(route("b2", "192.0.2.2"), Some((0, 2, "b")));
        assert_eq!(route("b1", "pve-b2.example.com"), Some((0, 1, "b")));
        // a node without a location falls back to another point of its remote
        assert_eq!(route("b3", "192.0.2.2"), Some((0, 1, "b")));
        // inside of the source cluster, or to an address of no remote
        assert_eq!(route("a2", "192.0.2.1"), None);
        assert_eq!(route("c1", "192.0.2.3"), None);

        // two remotes behind the same address cannot be told apart
        let remotes = [
            remote("a", &["192.0.2.1"]),
            remote("b", &["192.0.2.2:8006"]),
            remote("c", &["192.0.2.2:8007"]),
        ];
        let migration = migration("b1", "192.0.2.2");
        assert_eq!(migration_route(&remotes, &points, &migration), None);
    }

    #[test]
    fn test_migration_lookups() {
        let task = |upid: &str| TaskListItem {
            upid: upid.to_string(),
            node: "pve1".to_string(),
            pid: 0,
            pstart: 0,
            starttime: 0,
            worker_type: "qmigrate".to_string(),
            worker_id: None,
            user: "root@pam".to_string(),
            endtime: None,
            status: None,
        };
        let migration = RunningMigration {
            upid: "found".to_string(),
            remote: "a".to_string(),
            node: "pve1".to_string(),
            guest: "VM 100".to_string(),
            target_node: "pve2".to_string(),
            target_host: "192.0.2.2".to_string(),
        };
        let upids = |tasks: Vec<TaskListItem>| -> Vec<String> {
            tasks.into_iter().map(|task| task.upid).collect()
        };
        let forbidden = || {
            Error::from(proxmox_client::Error::Api(
                http::StatusCode::FORBIDDEN,
                "no access".to_string(),
            ))
        };

        let mut cache = HashMap::new();
        let tasks = [
            task("found"),
            task("refused"),
            task("later"),
            task("failed"),
        ];
        assert_eq!(
            upids(start_lookups(&mut cache, &tasks)),
            ["found", "refused", "later", "failed"]
        );
        // a running read is not started again
        assert!(start_lookups(&mut cache, &tasks).is_empty());

        finish_lookup(&mut cache, "found", Ok(Some(migration.clone())));
        finish_lookup(&mut cache, "refused", Err(forbidden()));
        finish_lookup(&mut cache, "later", Ok(None));
        finish_lookup(&mut cache, "failed", Err(Error::msg("connection refused")));
        assert_eq!(cache["found"], MigrationLookup::Found(migration));
        assert_eq!(cache["refused"], MigrationLookup::Refused);
        // only a log without target or a read that failed otherwise is read again
        assert_eq!(
            upids(start_lookups(&mut cache, &tasks)),
            ["later", "failed"]
        );

        // finished tasks are forgotten, but running reads only once they finish
        assert!(start_lookups(&mut cache, &tasks[..1]).is_empty());
        assert_eq!(cache.len(), 3);
        finish_lookup(&mut cache, "later", Ok(None));
        finish_lookup(&mut cache, "failed", Err(forbidden()));
        assert!(start_lookups(&mut cache, &tasks[..1]).is_empty());
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn test_parse_migration_target() {
        assert_eq!(
            parse_migration_target(
                "2026-11-13 10:00:00 starting migration of VM 100 to node 'pve2' (192.0.2.2)"
            ),
            Some(("VM 100", "pve2", "192.0.2.2")),
        );
        assert_eq!(
            parse_migration_target("starting migration of CT 101 to node 'n1' (pve.example.com)\n"),
            Some(("CT 101", "n1", "pve.example.com")),
        );
        assert_eq!(
            parse_migration_target("starting VM 100 on remote node 'pve2'"),
            None
        );
    }

    #[test]
    fn test_host_of() {
        assert_eq!(host_of("pve.example.com"), "pve.example.com");
        assert_eq!(host_of("pve.example.com:8006"), "pve.example.com");
        assert_eq!(host_of("192.0.2.2:443"), "192.0.2.2");
        assert_eq!(host_of("[2001:db8::2]:8006"), "2001:db8::2");
        assert_eq!(host_of("[2001:db8::2]"), "2001:db8::2");
        assert_eq!(host_of("2001:db8::2"), "2001:db8::2");
    }
}
