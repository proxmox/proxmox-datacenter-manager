use std::fmt::Write;
use std::rc::Rc;

use web_sys::HtmlElement;
use yew::virtual_dom::{VComp, VNode};

use proxmox_yew_comp::{rrd_value_renderer::render_bandwidth, utils::render_epoch};
use pwt::dom::DomSizeObserver;
use pwt::prelude::*;
use pwt::state::SharedState;
use pwt::widget::canvas::{Canvas, Path, SvgLength};
use pwt::widget::{Fa, get_unique_element_id};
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

use pdm_api_types::resource::{
    AsResourceView, PBS_DATASTORE_HIGH_USAGE_THRESHOLD, ResourceRrdData,
};
use pdm_api_types::views::{LeaderboardGraphType as GraphType, LeaderboardType};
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
    /// Usage threshold, or `None` for byte rates drawn relative to the highest visible rate.
    threshold: Option<f64>,
    graph_type: GraphType,
}

impl TopEntities {
    pub fn new(entities: Vec<TopEntity>, metrics_title: String, threshold: Option<f64>) -> Self {
        Self {
            entities,
            metrics_title,
            threshold: threshold.map(|value| value.clamp(0.001, 0.999)),
            graph_type: GraphType::default(),
        }
    }

    /// Builder style method to set how the usage over time is drawn.
    pub fn graph_type(mut self, graph_type: GraphType) -> Self {
        self.graph_type = graph_type;
        self
    }
}

/// Target width in pixels used to limit the number of buckets a graph is split into.
/// The RRD data can contain more points (e.g. 1440 for a day) than the graph is wide in pixels,
/// and every point makes the style or path data bigger without any visible difference.
fn pixels_per_bucket(graph_type: GraphType) -> f64 {
    match graph_type {
        // the gradient and lines interpolate between the points, so this looks the same as a point
        // per pixel
        GraphType::Heatmap | GraphType::Line | GraphType::Area => 2.0,
        // bars that are too thin cannot be told apart
        GraphType::Bar => 6.0,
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
    /// The index of the shown data point.
    index: usize,
    /// The length of the series when the tooltip was created.
    len: usize,
    id: String,
    value: Option<f64>,
    time: i64,
}

fn tooltip_for_position(
    resource: &Resource,
    rrd: &ResourceRrdData,
    relative_pos: f64,
) -> Option<TooltipInfo> {
    if rrd.data.is_empty() || !relative_pos.is_finite() {
        return None;
    }

    let len = rrd.data.len();
    // every data point covers the interval up to the next one
    let idx = (relative_pos * len as f64)
        .floor()
        .clamp(0.0, (len - 1) as f64) as usize;

    Some(TooltipInfo {
        index: idx,
        len,
        id: resource.global_id().to_string(),
        value: rrd.data[idx],
        time: (rrd.start + rrd.resolution * idx as u64) as i64,
    })
}

fn refresh_tooltip(tooltip: Option<TooltipInfo>, entities: &[TopEntity]) -> Option<TooltipInfo> {
    let info = tooltip?;
    let entity = entities
        .iter()
        .find(|entity| entity.resource.global_id() == info.id)?;
    let rrd = &entity.rrd_data;
    if rrd.data.is_empty() || rrd.data.len() != info.len || info.index >= rrd.data.len() {
        return None;
    }

    Some(TooltipInfo {
        value: rrd.data[info.index],
        time: (rrd.start + rrd.resolution * info.index as u64) as i64,
        ..info
    })
}

fn indicator_left_percent(index: usize, len: usize) -> Option<f64> {
    (index < len).then(|| (index as f64 + 0.5) * 100.0 / len as f64)
}

struct TopEntitiesComp {
    /// The graph data in the same order as the entities, the CSS background for
    /// [`GraphType::Heatmap`] and the SVG path data otherwise. Only calculated when the properties
    /// or the number of buckets change and not on every re-render, e.g. when moving the tooltip.
    graphs: Vec<AttrValue>,
    /// The maximum number of buckets the data of a graph gets split into.
    max_buckets: usize,
    /// The width of the graphs, see `measure_graph_width`.
    width: f64,
    /// Whether the graph width needs to be measured again after the next render, since the
    /// entities and with them the width of the name column changed.
    measure_width: bool,
    /// The ID of the SVG gradient used by all graphs except [`GraphType::Heatmap`].
    gradient_id: AttrValue,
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
        let mut this = Self {
            graphs: Vec::new(),
            max_buckets: 0,
            // the real width is only known after the first render, see `rendered`
            width: 0.0,
            measure_width: false,
            gradient_id: get_unique_element_id().into(),
            size_observer: None,
            root_ref: NodeRef::default(),
            tooltip_info: None,
            tooltip_ref: NodeRef::default(),
            tooltip_anchor: NodeRef::default(),
            _remote_list_handle,
        };
        this.update_graphs(ctx.props(), true);
        this
    }

    fn update(&mut self, ctx: &yew::Context<Self>, msg: Self::Message) -> bool {
        let props = ctx.props();
        let data = &props.entities;
        match msg {
            Msg::ShowTooltip(pointer_event, resource) => {
                let offset = pointer_event.offset_x();
                let target: Option<HtmlElement> = pointer_event.target_dyn_into();
                self.tooltip_info = target.and_then(|node| {
                    let width = node.get_bounding_client_rect().width();
                    let relative_pos = if width > 0.0 {
                        offset as f64 / width
                    } else {
                        f64::NAN
                    };
                    data.iter()
                        .find(|entity| entity.resource == resource)
                        .and_then(|entity| {
                            tooltip_for_position(&entity.resource, &entity.rrd_data, relative_pos)
                        })
                });
            }
            Msg::HideTooltip => {
                self.tooltip_info = None;
            }
            Msg::RemoteListChanged => {}
            Msg::Measure => {
                let Some(width) = self.measure_graph_width() else {
                    return false;
                };
                self.width = width;
                return self.update_graphs(props, false);
            }
        }

        true
    }

    fn changed(&mut self, ctx: &yew::Context<Self>, _old_props: &Self::Properties) -> bool {
        self.tooltip_info = refresh_tooltip(self.tooltip_info.take(), &ctx.props().entities);
        self.update_graphs(ctx.props(), true);
        self.measure_width = true;
        true
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();
        let mut list = Container::new()
            .padding(4)
            .class(Display::Grid)
            .class(AlignItems::Center)
            .style(
                "grid-template-columns",
                if props.threshold.is_none() {
                    "min-content max-content auto"
                } else {
                    "min-content auto"
                },
            )
            .style("gap", "var(--pwt-spacer-3)");
        let mut tooltip = None;
        let gradient_paint = AttrValue::from(format!("url(#{})", self.gradient_id));
        let data = &props.entities;
        for (entity, graph) in data.iter().zip(&self.graphs).rev() {
            let resource = &entity.resource;
            let remote = &entity.remote;

            let node = resource.as_resource_view().node().map(|n| n.to_string());
            let len = entity.rrd_data.data.len();

            let tooltip_anchor = self
                .tooltip_info
                .as_ref()
                .filter(|info| info.id == resource.global_id())
                .and_then(|info| {
                    let left = indicator_left_percent(info.index, len)?;
                    tooltip = Some(create_tooltip(remote, resource, info, props));
                    // a vertical line at the shown data point, which is at the same relative
                    // position as in the graphs, so it is clear which point the tooltip refers to
                    Some(
                        Container::new()
                            .style("position", "absolute")
                            .style("pointer-events", "none")
                            .style("top", "0")
                            .style("bottom", "0")
                            .style("width", "1px")
                            .style("background-color", INDICATOR_COLOR)
                            .style("left", format!("{left}%"))
                            .into_html_with_ref(self.tooltip_anchor.clone()),
                    )
                });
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

            if props.threshold.is_none() {
                let latest =
                    entity
                        .rrd_data
                        .data
                        .iter()
                        .enumerate()
                        .rev()
                        .find_map(|(idx, sample)| {
                            let rate = sample.as_ref()?;
                            let time =
                                entity.rrd_data.start + idx as u64 * entity.rrd_data.resolution;
                            Some(
                                Container::from_tag("time")
                                    .attribute("title", render_epoch(time as i64))
                                    .with_child(render_bandwidth(rate)),
                            )
                        });
                list.add_child(
                    Container::new()
                        .style("text-align", "end")
                        .style("font-variant-numeric", "tabular-nums")
                        .with_optional_child(latest),
                );
            }
            let mut graph_container = Container::new()
                .width(CssLength::Fraction(1.0))
                .class("line-usage-graph")
                .style("background-color", BACKGROUND_COLOR)
                .style("overflow", "hidden")
                .style("flex", "5 0")
                .onpointermove(ctx.link().callback({
                    let resource = resource.clone();
                    move |event| Msg::ShowTooltip(event, resource.clone())
                }))
                .onpointerleave(ctx.link().callback(|_| Msg::HideTooltip))
                .style("position", "relative")
                .with_optional_child(tooltip_anchor);

            match props.graph_type {
                GraphType::Heatmap => graph_container.set_style("background-image", graph.clone()),
                GraphType::Line => {
                    // the line is centered on the edges for no or full usage, so it needs some
                    // space outside of the graph to not get cut in half
                    graph_container.set_style("box-sizing", "border-box");
                    graph_container.set_style("padding-block", "0.75px");
                    graph_container.add_child(
                        graph_svg(
                            len,
                            Path::new()
                                .d(graph.clone())
                                .fill("none")
                                .stroke(gradient_paint.clone())
                                .stroke_width(1.5)
                                // the graph gets stretched, but the line should keep its width
                                .attribute("vector-effect", "non-scaling-stroke"),
                        )
                        .style("overflow", "visible"),
                    )
                }
                GraphType::Area | GraphType::Bar => graph_container.add_child(graph_svg(
                    len,
                    Path::new().d(graph.clone()).fill(gradient_paint.clone()),
                )),
            }

            list.add_child(graph_container);
        }
        Container::new()
            .class(FlexFit)
            .with_optional_child(
                (props.graph_type != GraphType::Heatmap)
                    .then(|| usage_gradient(self.gradient_id.clone(), props.threshold)),
            )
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
                            pwt::dom::align::Point::TopStart,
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

    /// Recalculates the graphs if forced or if the number of buckets changed. Returns whether they
    /// were recalculated.
    fn update_graphs(&mut self, props: &TopEntities, force: bool) -> bool {
        let max_buckets = (self.width / pixels_per_bucket(props.graph_type)).ceil() as usize;
        if !force && max_buckets == self.max_buckets {
            return false;
        }
        self.max_buckets = max_buckets;
        let scale = props.threshold.is_none().then(|| {
            props
                .entities
                .iter()
                .flat_map(|e| e.rrd_data.data.iter().flatten())
                .copied()
                .fold(1.0, f64::max)
        });
        self.graphs = props
            .entities
            .iter()
            .map(|entity| {
                let normalized;
                let data = if let Some(scale) = scale {
                    normalized = entity
                        .rrd_data
                        .data
                        .iter()
                        .map(|v| v.map(|v| v / scale))
                        .collect::<Vec<_>>();
                    &normalized
                } else {
                    &entity.rrd_data.data
                };
                match props.graph_type {
                    GraphType::Heatmap => heatmap_background(data, props.threshold, max_buckets),
                    GraphType::Line => line_path(data, max_buckets),
                    GraphType::Area => area_path(data, max_buckets),
                    GraphType::Bar => bar_path(data, max_buckets),
                }
            })
            .collect();
        true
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
    props: &TopEntities,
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
                .with_child(Container::from_tag("span").with_child(&props.metrics_title))
                .with_optional_child(info.value.map(|value| {
                    Container::from_tag("span").with_child(if props.threshold.is_none() {
                        render_bandwidth(&value)
                    } else {
                        format!("{:.2}%", value * 100.0)
                    })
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
// must stay visible on top of all usage colors
const INDICATOR_COLOR: &str = "var(--pwt-color-on-surface)";

const COLOR_SPACE: &str = "oklab";

/// The relative width of the gap between two bars of a [`GraphType::Bar`] graph.
const BAR_GAP: f64 = 0.25;

/// The color representing the given usage.
fn usage_color(value: f64, threshold: Option<f64>) -> String {
    let (ratio, high_color, low_color) = match threshold {
        None => (
            value,
            "var(--pwt-color-primary)",
            "var(--pwt-color-primary-container)",
        ),
        Some(t) if value < t => (value / t, WARN_COLOR, GOOD_COLOR),
        Some(t) => ((value - t) / (1.0 - t), ERR_COLOR, WARN_COLOR),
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

/// Returns the CSS 'background-image' value for a [`GraphType::Heatmap`] graph.
fn heatmap_background(
    data: &[Option<f64>],
    threshold: Option<f64>,
    max_buckets: usize,
) -> AttrValue {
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

// The SVG graphs use a coordinate system where the x coordinate is the index of the data point and
// the y coordinate goes from 1 for no usage at the bottom to 0 for full usage at the top, see
// `graph_svg`.

/// The SVG y coordinate of the given usage.
fn usage_y(value: f64) -> f64 {
    1.0 - value.clamp(0.0, 1.0)
}

/// Splits the bucketed data into segments without gaps, as (x, y) points in SVG coordinates. The
/// returned segments are never empty and contain at least two points.
fn line_segments(data: &[Option<f64>], max_buckets: usize) -> Vec<Vec<(f64, f64)>> {
    let mut segments = Vec::new();
    let mut segment = Vec::new();

    // a single point would not be visible, so draw it across its whole interval instead
    let finish = |segment: Vec<(Bucket, f64)>| match segment.as_slice() {
        [(bucket, y)] => vec![(bucket.start as f64, *y), (bucket.end as f64, *y)],
        _ => segment
            .iter()
            .map(|(bucket, y)| (bucket.center(), *y))
            .collect(),
    };

    for bucket in buckets(data, max_buckets) {
        match bucket.value {
            Some(value) => segment.push((bucket, usage_y(value))),
            None if !segment.is_empty() => segments.push(finish(std::mem::take(&mut segment))),
            None => {}
        }
    }

    if !segment.is_empty() {
        segments.push(finish(segment));
    }

    segments
}

/// Returns the SVG path data for a [`GraphType::Line`] graph.
fn line_path(data: &[Option<f64>], max_buckets: usize) -> AttrValue {
    let mut path = String::new();

    for segment in line_segments(data, max_buckets) {
        let mut command = 'M';
        for (x, y) in segment {
            let _ = write!(path, "{command}{x:.1},{y:.3}");
            command = 'L';
        }
    }

    path.into()
}

/// Returns the SVG path data for a [`GraphType::Area`] graph.
fn area_path(data: &[Option<f64>], max_buckets: usize) -> AttrValue {
    let mut path = String::new();

    for segment in line_segments(data, max_buckets) {
        // start at the bottom, follow the line and go back to the bottom to close the area
        let (start_x, _) = segment[0];
        let _ = write!(path, "M{start_x:.1},1");
        for (x, y) in segment {
            let _ = write!(path, "L{x:.1},{y:.3}");
        }
        path.push_str("V1Z");
    }

    path.into()
}

/// Returns the SVG path data for a [`GraphType::Bar`] graph.
fn bar_path(data: &[Option<f64>], max_buckets: usize) -> AttrValue {
    let mut path = String::new();

    for bucket in buckets(data, max_buckets) {
        let Some(value) = bucket.value else {
            continue;
        };

        // centered on the bucket position, like the points of the other graph types
        let width = (bucket.end - bucket.start) as f64 * (1.0 - BAR_GAP);
        let x = bucket.center() - width / 2.0;
        let _ = write!(path, "M{x:.2},1V{:.3}h{width:.2}V1Z", usage_y(value));
    }

    path.into()
}

/// Creates an SVG for the path of a graph with `len` data points, stretched to the size of its
/// parent.
fn graph_svg(len: usize, path: Path) -> Canvas {
    Canvas::new()
        .width(SvgLength::Fraction(1.0))
        .height(SvgLength::Fraction(1.0))
        .attribute("viewBox", format!("0 0 {len} 1"))
        .attribute("preserveAspectRatio", "none")
        .style("display", "block")
        // so that the pointer events for the tooltip always target the graph container
        .style("pointer-events", "none")
        .with_child(path)
}

/// Creates an invisible SVG with the vertical gradient used by the SVG graphs, which colors every
/// height with the color of the usage it represents. The stops in between approximate the
/// interpolation in the color space used by the heatmap graphs.
fn usage_gradient(id: AttrValue, threshold: Option<f64>) -> Canvas {
    const STEPS: u32 = 4;
    let middle = threshold.unwrap_or(0.5);
    let below = (0..STEPS).map(|step| middle * step as f64 / STEPS as f64);
    let above = (0..=STEPS).map(|step| middle + (1.0 - middle) * step as f64 / STEPS as f64);
    let stops: Html = below
        .chain(above)
        .map(|value| {
            html! {
                <stop
                    offset={value.to_string()}
                    style={format!("stop-color: {}", usage_color(value, threshold))}
                />
            }
        })
        .collect();

    // not using 'display: none', since some browsers then do not render the gradient at all
    Canvas::new()
        .width(0)
        .height(0)
        .style("position", "absolute")
        .with_child(html! {
            <defs>
                // user space coordinates, so that the colors map to the same values in every graph,
                // and a dynamic tag, since the html macro would lowercase the name
                <@{"linearGradient"} {id} gradientUnits="userSpaceOnUse" x1="0" y1="1" x2="0" y2="0">
                    {stops}
                </@>
            </defs>
        })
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
    graph_type: GraphType,
) -> Panel {
    let top_entities = top_entities.read();
    // a leaderboard added in the layout editor is only calculated once the layout is saved
    let data = top_entities
        .data
        .as_ref()
        .filter(|(lists, _)| lists.contains(&leaderboard_type))
        .map(|(_, data)| data);
    let io = data.and_then(|e| e.guest_io.iter().find(|io| io.ranking == leaderboard_type));
    let io_list = |title| {
        (
            io.map(|io| io.entries.clone()),
            title,
            tr!("No recent samples"),
            None,
        )
    };
    let (entities, metrics_title, metrics_empty_message, threshold) = match leaderboard_type {
        LeaderboardType::GuestNetIn => io_list(tr!("Network input")),
        LeaderboardType::GuestNetOut => io_list(tr!("Network output")),
        LeaderboardType::GuestDiskRead => io_list(tr!("Disk read rate")),
        LeaderboardType::GuestDiskWrite => io_list(tr!("Disk write rate")),
        LeaderboardType::GuestCpu => (
            data.map(|e| e.guest_cpu.clone()),
            tr!("CPU usage"),
            tr!("No guests available"),
            Some(0.85),
        ),
        LeaderboardType::GuestMemory => (
            data.map(|e| e.guest_memory.clone()),
            tr!("Memory usage"),
            tr!("No guests available"),
            Some(0.95),
        ),
        LeaderboardType::NodeCpu => (
            data.map(|e| e.node_cpu.clone()),
            tr!("CPU usage"),
            tr!("No nodes available"),
            Some(0.85),
        ),
        LeaderboardType::NodeMemory => (
            data.map(|e| e.node_memory.clone()),
            tr!("Memory usage"),
            tr!("No nodes available"),
            Some(0.95),
        ),
        LeaderboardType::StorageUsage => (
            data.map(|e| e.storage_usage.clone()),
            tr!("Usage"),
            tr!("No storages available"),
            Some(PBS_DATASTORE_HIGH_USAGE_THRESHOLD),
        ),
    };
    let loading = data.is_none() && top_entities.error.is_none();
    Panel::new()
        .with_optional_child((data.is_some() && entities.is_none()).then(|| {
            Container::new()
                .padding(4)
                .with_child(tr!("Ranking unavailable"))
        }))
        .with_optional_child(io.filter(|io| io.unavailable > 0).map(|io| {
            Container::new().padding_x(4).with_child(tr!(
                "Running guests without a recent sample: {0}",
                io.unavailable
            ))
        }))
        .with_optional_child(entities.map(|entities| {
            let html: Html = if entities.is_empty() {
                Row::new()
                    .padding(4)
                    .gap(2)
                    .with_child(Fa::new("info-circle").fixed_width())
                    .with_child(&metrics_empty_message)
                    .into()
            } else {
                TopEntities::new(entities, metrics_title, threshold)
                    .graph_type(graph_type)
                    .into()
            };

            html
        }))
        .with_optional_child(loading.then(loading_column))
        .with_optional_child(
            top_entities
                .error
                .as_ref()
                .map(|err| error_message(&crate::error_text(err))),
        )
}

#[cfg(test)]
mod tests {
    use pdm_api_types::resource::{PveStorageResource, Resource, ResourceRrdData, TopEntity};

    use super::{indicator_left_percent, refresh_tooltip, tooltip_for_position};

    fn test_resource(id: &str) -> Resource {
        Resource::PveStorage(PveStorageResource {
            disk: 0,
            maxdisk: 100,
            id: id.to_string(),
            storage: "local".to_string(),
            node: "pve1".to_string(),
            status: "available".to_string(),
            shared: false,
        })
    }

    fn test_entity(id: &str, start: u64, resolution: u64, data: Vec<Option<f64>>) -> TopEntity {
        TopEntity {
            remote: "remote-a".to_string(),
            resource: test_resource(id),
            rrd_data: ResourceRrdData {
                start,
                resolution,
                data,
            },
        }
    }

    #[test]
    fn tooltip_skips_empty_series() {
        let resource = test_resource("remote/a/storage/local");
        let empty = ResourceRrdData {
            start: 1000,
            resolution: 60,
            data: Vec::new(),
        };
        assert!(tooltip_for_position(&resource, &empty, 0.5).is_none());
        assert!(tooltip_for_position(&resource, &empty, 0.0).is_none());

        let non_empty = ResourceRrdData {
            start: 1000,
            resolution: 60,
            data: vec![Some(0.4)],
        };
        for pos in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(tooltip_for_position(&resource, &non_empty, pos).is_none());
        }
        assert_eq!(indicator_left_percent(0, 0), None);
    }

    #[test]
    fn tooltip_handles_singleton_series() {
        let resource = test_resource("remote/a/storage/local");
        let singleton = ResourceRrdData {
            start: 1000,
            resolution: 60,
            data: vec![Some(0.75)],
        };
        for pos in [-0.1, 0.0, 0.5, 1.0] {
            let info = tooltip_for_position(&resource, &singleton, pos).unwrap();
            assert_eq!(info.index, 0);
            assert_eq!(info.len, 1);
            assert_eq!(info.id, resource.global_id());
            assert_eq!(info.value, Some(0.75));
            assert_eq!(info.time, 1000);
        }
        assert_eq!(indicator_left_percent(0, 1), Some(50.0));
        assert_eq!(indicator_left_percent(1, 1), None);
    }

    #[test]
    fn tooltip_refresh_updates_same_length_and_clears_shorter_or_empty_series() {
        let id = "remote/a/storage/local";
        let initial = test_entity(
            id,
            1000,
            60,
            vec![Some(0.1), Some(0.2), Some(0.3), Some(0.4)],
        );

        let at_start = tooltip_for_position(&initial.resource, &initial.rrd_data, 0.0).unwrap();
        let at_end = tooltip_for_position(&initial.resource, &initial.rrd_data, 0.99).unwrap();
        assert_eq!(at_start.index, 0);
        assert_eq!(at_end.index, 3);
        assert_eq!(indicator_left_percent(at_end.index, at_end.len), Some(87.5));

        // shorter series invalidates both index 0 and an out-of-range index
        let shorter = vec![test_entity(id, 1060, 60, vec![Some(0.5), Some(0.6)])];
        assert!(refresh_tooltip(Some(at_start), &shorter).is_none());
        assert!(refresh_tooltip(Some(at_end), &shorter).is_none());

        // empty series invalidates hovered tooltip
        let hovered = tooltip_for_position(&initial.resource, &initial.rrd_data, 0.5).unwrap();
        assert_eq!(hovered.index, 2);
        let empty = vec![test_entity(id, 1060, 60, Vec::new())];
        assert!(refresh_tooltip(Some(hovered), &empty).is_none());

        // absent entity invalidates hovered tooltip
        let hovered = tooltip_for_position(&initial.resource, &initial.rrd_data, 0.5).unwrap();
        let other = vec![test_entity(
            "remote/a/storage/other",
            1060,
            60,
            vec![Some(0.1), Some(0.2), Some(0.3), Some(0.4)],
        )];
        assert!(refresh_tooltip(Some(hovered), &other).is_none());

        // same length refreshes value and timestamp in place
        let hovered = tooltip_for_position(&initial.resource, &initial.rrd_data, 0.5).unwrap();
        let updated = vec![test_entity(
            id,
            1060,
            60,
            vec![Some(0.2), Some(0.3), Some(0.85), None],
        )];
        assert!(refresh_tooltip(None, &updated).is_none());
        let refreshed = refresh_tooltip(Some(hovered), &updated).unwrap();
        assert_eq!(refreshed.index, 2);
        assert_eq!(refreshed.len, 4);
        assert_eq!(refreshed.id, id);
        assert_eq!(refreshed.value, Some(0.85));
        assert_eq!(refreshed.time, 1180);
    }
}
