use std::rc::Rc;

use web_sys::HtmlElement;
use yew::virtual_dom::{VComp, VNode};

use proxmox_yew_comp::utils::render_epoch;
use pwt::dom::DomSizeObserver;
use pwt::prelude::*;
use pwt::state::SharedState;
use pwt::widget::Fa;
use pwt::{
    css::{AlignItems, Display, FlexFit, JustifyContent},
    dom::align::{AlignOptions, align_to},
    props::{
        ContainerBuilder, CssLength, CssPaddingBuilder, EventSubscriber, IntoVTag, WidgetBuilder,
        WidgetStyleBuilder,
    },
    tr,
    widget::{ActionIcon, Column, Container, Panel, Row, error_message},
};

use pdm_api_types::resource::{AsResourceView, PBS_DATASTORE_HIGH_USAGE_THRESHOLD};
use pdm_api_types::views::LeaderboardType;
use pdm_client::types::{Resource, TopEntity};

use crate::{LoadResult, RemoteList};
use crate::{
    dashboard::loading_column,
    get_deep_url, navigate_to,
    renderer::{render_resource_icon, render_resource_name},
};

#[derive(Properties, PartialEq)]
pub struct TopEntities {
    entities: Vec<TopEntity>,
    metrics_title: String,
    /// The threshold for the oklab color gradient relaying how much load there is.
    /// Will be clamped between 0.001 and 0.999 to ensure invariants to avoid division by zero.
    threshold: f64,
}

impl TopEntities {
    pub fn new(entities: Vec<TopEntity>, metrics_title: String, threshold: f64) -> Self {
        Self {
            entities,
            metrics_title,
            threshold: threshold.clamp(0.001, 0.999),
        }
    }
}

impl From<TopEntities> for VNode {
    fn from(val: TopEntities) -> Self {
        let comp = VComp::new::<TopEntitiesComp>(Rc::new(val), None);
        VNode::from(comp)
    }
}

pub enum Msg {
    ShowTooltip(PointerEvent, Resource),
    HideTooltip,
    RemoteListChanged,
    /// Measure the graph width again, e.g. when the size of the component changed.
    Measure,
}

struct TooltipInfo {
    pos: i32,
    id: String,
    value: Option<f64>,
    time: i64,
}

struct TopEntitiesComp {
    /// The graph backgrounds in the same order as the entities, only calculated when the
    /// properties or the number of buckets change and not on every re-render, e.g. when moving the
    /// tooltip.
    graph_backgrounds: Vec<AttrValue>,
    /// The maximum number of buckets the data of a graph gets split into.
    max_buckets: usize,
    /// Whether the graph width needs to be measured again after the next render, since the
    /// entities and with them the width of the name column changed.
    measure_width: bool,
    size_observer: Option<DomSizeObserver>,
    root_ref: NodeRef,
    tooltip_info: Option<TooltipInfo>,
    tooltip_ref: NodeRef,
    tooltip_anchor: NodeRef,
    _remote_list_handle: ContextHandle<RemoteList>,
}

impl Component for TopEntitiesComp {
    type Message = Msg;
    type Properties = TopEntities;

    fn create(ctx: &yew::Context<Self>) -> Self {
        let (_, _remote_list_handle) = ctx
            .link()
            .context(ctx.link().callback(|_: RemoteList| Msg::RemoteListChanged))
            .expect("no remote list context");
        // the real width is only known after the first render, see `rendered`
        let max_buckets = 0;
        Self {
            graph_backgrounds: graph_backgrounds(ctx.props(), max_buckets),
            max_buckets,
            measure_width: false,
            size_observer: None,
            root_ref: NodeRef::default(),
            tooltip_info: None,
            tooltip_ref: NodeRef::default(),
            tooltip_anchor: NodeRef::default(),
            _remote_list_handle,
        }
    }

    fn update(&mut self, ctx: &yew::Context<Self>, msg: Self::Message) -> bool {
        let props = ctx.props();
        let data = &props.entities;
        match msg {
            Msg::ShowTooltip(pointer_event, resource) => {
                let offset = pointer_event.offset_x();
                let target: Option<HtmlElement> = pointer_event.target_dyn_into();
                if let Some(node) = target {
                    let relative_pos = offset as f64 / node.get_bounding_client_rect().width();
                    for entity in data.iter() {
                        let rrd = &entity.rrd_data;
                        if entity.resource != resource {
                            continue;
                        }
                        if rrd.data.is_empty() {
                            self.tooltip_info = None;
                            break;
                        }

                        // every data point covers the interval up to the next one
                        let idx = (relative_pos * rrd.data.len() as f64)
                            .floor()
                            .clamp(0.0, (rrd.data.len() - 1) as f64)
                            as usize;

                        self.tooltip_info = Some(TooltipInfo {
                            pos: offset,
                            id: resource.global_id().to_string(),
                            value: rrd.data.get(idx).copied().unwrap_or_default(),
                            time: (rrd.start + rrd.resolution * idx as u64) as i64,
                        });

                        break;
                    }
                }
            }
            Msg::HideTooltip => {
                self.tooltip_info = None;
            }
            Msg::RemoteListChanged => {}
            Msg::Measure => {
                let Some(width) = self.measure_graph_width() else {
                    return false;
                };
                let max_buckets = (width / PIXELS_PER_BUCKET).ceil() as usize;
                if max_buckets == self.max_buckets {
                    return false;
                }
                self.max_buckets = max_buckets;
                self.graph_backgrounds = graph_backgrounds(props, max_buckets);
            }
        }

        true
    }

    fn changed(&mut self, ctx: &yew::Context<Self>, _old_props: &Self::Properties) -> bool {
        self.graph_backgrounds = graph_backgrounds(ctx.props(), self.max_buckets);
        self.measure_width = true;
        true
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();
        let mut list = Container::new()
            .padding(4)
            .class(Display::Grid)
            .class(AlignItems::Center)
            .style("grid-template-columns", "min-content auto")
            .style("gap", "var(--pwt-spacer-3)");
        let mut tooltip = None;
        let data = &props.entities;
        for (entity, graph_background) in data.iter().zip(&self.graph_backgrounds).rev() {
            let resource = &entity.resource;
            let remote = &entity.remote;

            let node = resource.as_resource_view().node().map(|n| n.to_string());

            let tooltip_anchor = if let Some(info) = self.tooltip_info.as_ref() {
                if info.id == resource.global_id() {
                    tooltip = Some(create_tooltip(remote, resource, info, &props.metrics_title));
                    Some(
                        Container::new()
                            .style("position", "absolute")
                            .style("pointer-events", "none")
                            .style("left", format!("{}px", info.pos))
                            .into_html_with_ref(self.tooltip_anchor.clone()),
                    )
                } else {
                    None
                }
            } else {
                None
            };
            list.add_child(
                Row::new()
                    .onclick({
                        let link = ctx.link().clone();
                        let remote = remote.clone();
                        let resource = resource.clone();
                        move |_| {
                            navigate_to(&link, &remote, Some(&resource));
                        }
                    })
                    .style("cursor", "pointer")
                    .gap(2)
                    .class(AlignItems::Center)
                    .with_child(render_resource_icon(resource))
                    .with_child(Container::from_tag("span").with_child(remote))
                    .with_child(Container::from_tag("span").with_child("-"))
                    .with_child(entity_name(resource))
                    .with_flex_spacer()
                    .with_optional_child(
                        get_deep_url(ctx.link(), remote, node.as_deref(), &resource.id()).map(
                            |url| {
                                ActionIcon::new("fa fa-external-link").on_activate(move |_| {
                                    let _ = web_sys::window().unwrap().open_with_url(&url.href());
                                })
                            },
                        ),
                    )
                    .style("white-space", "nowrap"),
            );

            list.add_child(
                Container::new()
                    .width(CssLength::Fraction(1.0))
                    .class("line-usage-graph")
                    .style("background-image", graph_background.clone())
                    .style("flex", "5 0")
                    .onpointermove(ctx.link().callback({
                        let resource = resource.clone();
                        move |event| Msg::ShowTooltip(event, resource.clone())
                    }))
                    .onpointerleave(ctx.link().callback(|_| Msg::HideTooltip))
                    .style("position", "relative")
                    .with_optional_child(tooltip_anchor),
            );
        }
        Container::new()
            .class(FlexFit)
            .with_child(list)
            .with_optional_child(tooltip.map(|tooltip| {
                Container::new()
                    .attribute("role", "tooltip")
                    .attribute("aria-live", "polite")
                    .attribute("data-show", "")
                    .class("pwt-tooltip")
                    .class("pwt-tooltip-rich")
                    .with_child(tooltip)
                    .into_html_with_ref(self.tooltip_ref.clone())
            }))
            .into_html_with_ref(self.root_ref.clone())
    }

    fn rendered(&mut self, ctx: &yew::Context<Self>, first_render: bool) {
        if first_render {
            if let Some(el) = self.root_ref.cast::<web_sys::Element>() {
                let link = ctx.link().clone();
                self.size_observer = Some(DomSizeObserver::new(&el, move |_: (f64, f64)| {
                    link.send_message(Msg::Measure);
                }));
            }
        } else if self.measure_width {
            self.measure_width = false;
            ctx.link().send_message(Msg::Measure);
        }

        if let Some(tooltip_node) = self.tooltip_ref.get() {
            if let Some(anchor) = self.tooltip_anchor.get() {
                let _ = align_to(
                    anchor,
                    tooltip_node,
                    Some(
                        AlignOptions::new(
                            pwt::dom::align::Point::BottomStart,
                            pwt::dom::align::Point::TopStart,
                            pwt::dom::align::GrowDirection::None,
                        )
                        .offset(20.0, 20.0),
                    ),
                );
            }
        }
    }
}

impl TopEntitiesComp {
    /// Returns the width of the graphs, which share the grid column next to the names, or `None`
    /// if there is no graph.
    fn measure_graph_width(&self) -> Option<f64> {
        let graph = self
            .root_ref
            .cast::<web_sys::Element>()?
            .query_selector(".line-usage-graph")
            .ok()??;
        Some(graph.get_bounding_client_rect().width())
    }
}

/// The name of a resource, with the node for a storage that is not shared, as such storages often
/// have the same name on every node.
fn entity_name(resource: &Resource) -> String {
    match resource {
        Resource::PveStorage(storage) if !storage.shared => {
            format!("{} ({})", storage.storage, storage.node)
        }
        _ => render_resource_name(resource, false),
    }
}

fn create_tooltip(
    remote: &str,
    resource: &Resource,
    info: &TooltipInfo,
    metrics_title: &str,
) -> Column {
    Column::new()
        .min_width(200)
        .gap(2)
        // TRANSLATORS: For example "resource on Remote 'HAL 9000'"
        .with_child(Container::from_tag("h6").with_child(tr! {
            "{0} on Remote '{1}'",
            entity_name(resource),
            remote
        }))
        .with_child(
            Row::new()
                .class(JustifyContent::SpaceBetween)
                .gap(2)
                .with_child(Container::from_tag("span").with_child(metrics_title))
                .with_optional_child(info.value.map(|value| {
                    Container::from_tag("span").with_child(format!("{:.2}%", value * 100.0))
                }))
                .with_optional_child(
                    info.value
                        .is_none()
                        .then_some(Container::from_tag("span").with_child(tr!("No data"))),
                ),
        )
        .with_child(
            Row::new()
                .class(JustifyContent::SpaceBetween)
                .gap(2)
                .with_child(Container::from_tag("span").with_child(tr!("Time")))
                .with_child(render_epoch(info.time)),
        )
}

const GOOD_COLOR: &str = "var(--pwt-color-success)";
const WARN_COLOR: &str = "var(--pwt-color-warning)";
const ERR_COLOR: &str = "var(--pwt-color-error)";
const BACKGROUND_COLOR: &str = "var(--pwt-color-surface)";

const COLOR_SPACE: &str = "oklab";

/// Target width in pixels used to limit the number of buckets a graph is split into.
/// The RRD data can contain more points (e.g. 1440 for a day) than the graph is wide in pixels,
/// and every point makes the style bigger without any visible difference. Since the gradient
/// interpolates between the color stops, this looks the same as a stop per pixel.
const PIXELS_PER_BUCKET: f64 = 2.0;

fn usage_color(value: f64, threshold: f64) -> String {
    let (ratio, high_color, low_color) = if value < threshold {
        (value / threshold, WARN_COLOR, GOOD_COLOR)
    } else {
        (
            (value - threshold) / (1.0 - threshold),
            ERR_COLOR,
            WARN_COLOR,
        )
    };

    match (ratio.clamp(0.0, 1.0) * 100.0).round() as u8 {
        0 => low_color.to_string(),
        100 => high_color.to_string(),
        percent => format!("color-mix(in {COLOR_SPACE}, {high_color} {percent}%, {low_color})"),
    }
}

/// A range of data points with the highest of their values.
struct Bucket {
    start: usize,
    end: usize,
    value: Option<f64>,
}

impl Bucket {
    /// The position of the bucket, in units of data point indices. Every data point covers the
    /// interval up to the next one, so this is the center of all intervals of the bucket.
    fn center(&self) -> f64 {
        (self.start + self.end) as f64 / 2.0
    }
}

/// Splits the data points into at most `max_buckets` buckets of about the same size.
fn buckets(data: &[Option<f64>], max_buckets: usize) -> impl Iterator<Item = Bucket> + '_ {
    // the rrd data sometimes contains a last data point that was not collected yet, which should
    // not be shown as a gap
    let points = match data.split_last() {
        Some((None, rest)) => rest,
        _ => data,
    };
    let bucket_count = points.len().min(max_buckets);

    (0..bucket_count).map(move |bucket| {
        let start = bucket * points.len() / bucket_count;
        let end = (bucket + 1) * points.len() / bucket_count;

        // the highest value instead of the average, so that short spikes stay visible
        let max = points[start..end]
            .iter()
            .flatten()
            .copied()
            .reduce(f64::max);

        Bucket {
            start,
            end,
            value: max,
        }
    })
}

/// Returns the CSS 'background-image' value for the usage graph of the given data.
fn graph_background(data: &[Option<f64>], threshold: f64, max_buckets: usize) -> AttrValue {
    let len = data.len() as f64;

    // color stops as (color, start, end), with the positions in percent
    let mut stops: Vec<(String, f64, f64)> = Vec::new();
    for bucket in buckets(data, max_buckets) {
        let (color, start_pos, end_pos) = match bucket.value {
            Some(value) => {
                let pos = bucket.center() * 100.0 / len;
                (usage_color(value, threshold), pos, pos)
            }
            None => (
                BACKGROUND_COLOR.to_string(),
                bucket.start as f64 * 100.0 / len,
                bucket.end as f64 * 100.0 / len,
            ),
        };

        match stops.last_mut() {
            // extending the previous stop renders identically, but keeps the gradient short
            Some((last_color, _, last_end)) if *last_color == color => *last_end = end_pos,
            _ => stops.push((color, start_pos, end_pos)),
        }
    }

    match stops.as_slice() {
        [] => return AttrValue::Static("none"),
        // older browsers need at least two color stops, so write out the single color twice
        [(color, _, _)] => return format!("linear-gradient({color}, {color})").into(),
        _ => {}
    }

    let stops: Vec<String> = stops
        .into_iter()
        .map(|(color, start, end)| {
            let (start, end) = (format!("{start:.1}%"), format!("{end:.1}%"));
            // a stop that does not span a range only needs a single position
            if start == end {
                format!("{color} {start}")
            } else {
                format!("{color} {start} {end}")
            }
        })
        .collect();

    format!(
        "linear-gradient(in {COLOR_SPACE} to right, {})",
        stops.join(", ")
    )
    .into()
}

/// Returns the graph backgrounds for all entities.
fn graph_backgrounds(props: &TopEntities, max_buckets: usize) -> Vec<AttrValue> {
    props
        .entities
        .iter()
        .map(|entity| graph_background(&entity.rrd_data.data, props.threshold, max_buckets))
        .collect()
}

/// Create a leaderboard panel from the data of the calculated leaderboards.
pub fn create_top_entities_panel(
    top_entities: SharedState<
        LoadResult<
            (Vec<LeaderboardType>, pdm_api_types::resource::TopEntities),
            proxmox_client::Error,
        >,
    >,
    leaderboard_type: LeaderboardType,
) -> Panel {
    let top_entities = top_entities.read();
    // a leaderboard added in the layout editor is only calculated once the layout is saved
    let data = top_entities
        .data
        .as_ref()
        .filter(|(lists, _)| lists.contains(&leaderboard_type))
        .map(|(_, data)| data);
    let (entities, metrics_title, metrics_empty_message, threshold) = match leaderboard_type {
        LeaderboardType::GuestCpu => (
            data.map(|e| e.guest_cpu.clone()),
            tr!("CPU usage"),
            tr!("No guests available"),
            0.85,
        ),
        LeaderboardType::GuestMemory => (
            data.map(|e| e.guest_memory.clone()),
            tr!("Memory usage"),
            tr!("No guests available"),
            0.95,
        ),
        LeaderboardType::NodeCpu => (
            data.map(|e| e.node_cpu.clone()),
            tr!("CPU usage"),
            tr!("No nodes available"),
            0.85,
        ),
        LeaderboardType::NodeMemory => (
            data.map(|e| e.node_memory.clone()),
            tr!("Memory usage"),
            tr!("No nodes available"),
            0.95,
        ),
        LeaderboardType::StorageUsage => (
            data.map(|e| e.storage_usage.clone()),
            tr!("Usage"),
            tr!("No storages available"),
            PBS_DATASTORE_HIGH_USAGE_THRESHOLD,
        ),
    };
    let loading = entities.is_none() && top_entities.error.is_none();
    Panel::new()
        .with_optional_child(entities.and_then(|entities| {
            let html: Html = if entities.is_empty() {
                Row::new()
                    .padding(4)
                    .gap(2)
                    .with_child(Fa::new("info-circle").fixed_width())
                    .with_child(&metrics_empty_message)
                    .into()
            } else {
                TopEntities::new(entities, metrics_title, threshold).into()
            };

            Some(html)
        }))
        .with_optional_child(loading.then(loading_column))
        .with_optional_child(
            top_entities
                .error
                .as_ref()
                .map(|err| error_message(&crate::error_text(err))),
        )
}
