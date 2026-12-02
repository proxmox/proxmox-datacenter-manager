use yew::html::IntoEventCallback;
use yew::virtual_dom::{VComp, VNode};

use pwt::prelude::*;
use pwt::widget::form::{Checkbox, Combobox, DisplayField, Field};
use pwt::widget::{Button, Dialog, InputPanel, Row};
use pwt_macros::builder;

use pdm_api_types::remotes::RemoteType;
use pdm_api_types::resource::GuestType;
use pdm_api_types::views::{
    LeaderboardGraphType, LeaderboardType, NodeResourceType, RowWidget, TaskListMode,
    TaskSummaryGrouping, WidgetType,
};

use super::leaderboard_label;

/// Returns the name of the kind of widget, independent of its options.
pub fn widget_type_name(widget_type: &WidgetType) -> String {
    match widget_type {
        WidgetType::NodeAttention => tr!("Nodes Needing Attention"),
        WidgetType::Nodes { .. } => tr!("Node Panel"),
        WidgetType::Guests { .. } => tr!("Guest Panel"),
        WidgetType::PbsDatastores => tr!("PBS Datastores"),
        WidgetType::Remotes { .. } => tr!("Remote Panel"),
        WidgetType::Subscription => tr!("Subscription Panel"),
        WidgetType::Updates => tr!("Updates Panel"),
        WidgetType::Sdn => tr!("SDN Panel"),
        WidgetType::Ceph => tr!("Ceph Panel"),
        WidgetType::Leaderboard { .. } => tr!("Leaderboard"),
        WidgetType::TaskList { .. } => tr!("Task List"),
        WidgetType::TaskSummary { .. } => tr!("Task Summary"),
        WidgetType::ResourceTree => tr!("Resource Tree"),
        WidgetType::NodeResourceGauge { .. } => tr!("Resource Usage"),
        WidgetType::Map => tr!("Map"),
        WidgetType::UnknownWidget { widget_type, .. } => {
            tr!("Unknown Widget of type '{0}'", widget_type)
        }
    }
}

#[derive(Properties, PartialEq)]
#[builder]
/// Shows and edits the options of a single dashboard widget.
///
/// Every change is emitted immediately via `on_change`, so that the dashboard can show a live
/// preview of the widget.
pub struct WidgetOptions {
    widget: RowWidget,

    #[builder_cb(IntoEventCallback, into_event_callback, RowWidget)]
    #[prop_or_default]
    on_change: Option<Callback<RowWidget>>,

    #[builder_cb(IntoEventCallback, into_event_callback, ())]
    #[prop_or_default]
    on_close: Option<Callback<()>>,
}

impl WidgetOptions {
    pub fn new(widget: RowWidget) -> Self {
        yew::props!(Self { widget })
    }
}

impl From<WidgetOptions> for VNode {
    fn from(val: WidgetOptions) -> Self {
        let comp = VComp::new::<WidgetOptionsComp>(std::rc::Rc::new(val), None);
        VNode::from(comp)
    }
}

struct WidgetOptionsComp;

impl Component for WidgetOptionsComp {
    type Message = ();
    type Properties = WidgetOptions;

    fn create(_ctx: &Context<Self>) -> Self {
        Self
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let props = ctx.props();
        let widget = &props.widget;
        let on_change = props.on_change.clone().unwrap_or_default();

        let set_title = on_change.reform({
            let widget = widget.clone();
            move |title: String| RowWidget {
                title: (!title.trim().is_empty()).then_some(title),
                ..widget.clone()
            }
        });
        let set_type = on_change.reform({
            let widget = widget.clone();
            move |r#type| RowWidget {
                r#type,
                ..widget.clone()
            }
        });

        let mut panel = InputPanel::new()
            .field_width("min(28em, 70vw)")
            .padding(4)
            .with_field(
                tr!("Type"),
                DisplayField::new().value(widget_type_name(&widget.r#type)),
            )
            .with_field(
                tr!("Title"),
                Field::new()
                    .placeholder(tr!("Default"))
                    .value(widget.title.clone().unwrap_or_default())
                    .on_change(set_title),
            );

        match &widget.r#type {
            WidgetType::Nodes { remote_type } => {
                panel.add_field(
                    tr!("Remote Type"),
                    remote_type_selector(
                        *remote_type,
                        set_type.reform(|remote_type| WidgetType::Nodes { remote_type }),
                    ),
                );
            }
            WidgetType::Guests { guest_type } => {
                panel.add_field(
                    tr!("Guest Type"),
                    option_selector(
                        *guest_type,
                        vec![
                            (None, tr!("All Guests")),
                            (Some(GuestType::Qemu), tr!("Virtual Machines")),
                            (Some(GuestType::Lxc), tr!("Linux Containers")),
                        ],
                        set_type.reform(|guest_type| WidgetType::Guests { guest_type }),
                    ),
                );
            }
            WidgetType::Remotes { show_wizard } => {
                panel.add_field(
                    tr!("Show Add Buttons"),
                    Checkbox::new().checked(*show_wizard).on_change(
                        set_type.reform(|show_wizard| WidgetType::Remotes { show_wizard }),
                    ),
                );
            }
            &WidgetType::Leaderboard {
                leaderboard_type,
                graph_type,
            } => {
                panel.add_field(
                    tr!("Ranking"),
                    option_selector(
                        leaderboard_type,
                        [
                            LeaderboardType::GuestCpu,
                            LeaderboardType::GuestMemory,
                            LeaderboardType::GuestNetIn,
                            LeaderboardType::GuestNetOut,
                            LeaderboardType::GuestDiskRead,
                            LeaderboardType::GuestDiskWrite,
                            LeaderboardType::NodeCpu,
                            LeaderboardType::NodeMemory,
                            LeaderboardType::StorageUsage,
                        ]
                        .into_iter()
                        .map(|ty| (ty, leaderboard_label(ty)))
                        .collect(),
                        set_type.reform(move |leaderboard_type| WidgetType::Leaderboard {
                            leaderboard_type,
                            graph_type,
                        }),
                    ),
                );
                panel.add_field(
                    tr!("Graph Type"),
                    option_selector(
                        graph_type,
                        vec![
                            (LeaderboardGraphType::Heatmap, tr!("Heatmap")),
                            (LeaderboardGraphType::Line, tr!("Line Graph")),
                            (LeaderboardGraphType::Area, tr!("Area Graph")),
                            (LeaderboardGraphType::Bar, tr!("Bar Graph")),
                        ],
                        set_type.reform(move |graph_type| WidgetType::Leaderboard {
                            leaderboard_type,
                            graph_type,
                        }),
                    ),
                );
            }
            WidgetType::TaskList { mode } => panel.add_field(
                tr!("Tasks"),
                option_selector(
                    *mode,
                    vec![
                        (TaskListMode::Failed, tr!("Failed")),
                        (TaskListMode::Running, tr!("Running")),
                        (TaskListMode::Migrations, tr!("Migrations")),
                    ],
                    set_type.reform(|mode| WidgetType::TaskList { mode }),
                ),
            ),
            WidgetType::TaskSummary { grouping } => {
                panel.add_field(
                    tr!("Grouping"),
                    option_selector(
                        *grouping,
                        vec![
                            (TaskSummaryGrouping::Category, tr!("By Category")),
                            (
                                TaskSummaryGrouping::Remote,
                                tr!("By Remote, Sorted by Failed Tasks"),
                            ),
                        ],
                        set_type.reform(|grouping| WidgetType::TaskSummary { grouping }),
                    ),
                );
            }
            &WidgetType::NodeResourceGauge {
                resource,
                remote_type,
            } => {
                panel.add_field(
                    tr!("Resource"),
                    option_selector(
                        resource,
                        vec![
                            (None, tr!("All Resources")),
                            (Some(NodeResourceType::Cpu), tr!("CPU")),
                            (Some(NodeResourceType::Memory), tr!("Memory")),
                            (Some(NodeResourceType::Storage), tr!("Storage")),
                        ],
                        set_type.reform(move |resource| WidgetType::NodeResourceGauge {
                            resource,
                            remote_type,
                        }),
                    ),
                );
                panel.add_field(
                    tr!("Remote Type"),
                    remote_type_selector(
                        remote_type,
                        set_type.reform(move |remote_type| WidgetType::NodeResourceGauge {
                            resource,
                            remote_type,
                        }),
                    ),
                );
            }
            WidgetType::NodeAttention
            | WidgetType::PbsDatastores
            | WidgetType::Subscription
            | WidgetType::Updates
            | WidgetType::Sdn
            | WidgetType::Ceph
            | WidgetType::ResourceTree
            | WidgetType::Map
            | WidgetType::UnknownWidget { .. } => {}
        }

        // changes apply right away, so closing is all that is left to do
        let close = Row::new()
            .class(pwt::css::JustifyContent::FlexEnd)
            .padding_x(4)
            .padding_bottom(4)
            .with_child(Button::new(tr!("Close")).on_activate({
                let on_close = props.on_close.clone();
                move |_| {
                    if let Some(on_close) = &on_close {
                        on_close.emit(());
                    }
                }
            }));
        Dialog::new(tr!("Widget Options"))
            .on_close(props.on_close.clone())
            .with_child(panel)
            .with_child(close)
            .into()
    }
}

fn remote_type_selector(
    current: Option<RemoteType>,
    on_select: Callback<Option<RemoteType>>,
) -> Combobox {
    option_selector(
        current,
        vec![
            (None, tr!("All")),
            (Some(RemoteType::Pve), tr!("Virtual Environment")),
            (Some(RemoteType::Pbs), tr!("Backup Server")),
        ],
        on_select,
    )
}

/// Creates a combobox to select one of the given values, labeled by the accompanying text.
fn option_selector<T: Copy + PartialEq + 'static>(
    current: T,
    options: Vec<(T, String)>,
    on_select: Callback<T>,
) -> Combobox {
    let current = options
        .iter()
        .position(|(value, _)| *value == current)
        .map(|idx| idx.to_string());
    let values: Vec<T> = options.iter().map(|(value, _)| *value).collect();

    Combobox::from_key_value_pairs(
        options
            .into_iter()
            .enumerate()
            .map(|(idx, (_, label))| (idx.to_string(), label)),
    )
    .required(true)
    .value(current)
    .on_change(move |key: String| {
        if let Some(value) = key.parse::<usize>().ok().and_then(|idx| values.get(idx)) {
            on_select.emit(*value);
        }
    })
}
