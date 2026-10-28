use std::rc::Rc;

use yew::{
    AttrValue, Callback, Component, Properties, html,
    html::IntoPropValue,
    virtual_dom::{VComp, VNode},
};

use pbs_api_types::TaskListItem;
use pdm_api_types::RemoteUpid;

use proxmox_yew_comp::{
    TaskViewer, Tasks, percent_encoding::percent_encode_component, utils::render_epoch_short,
};

use pwt::{
    css::{FlexFit, JustifyContent},
    props::{ContainerBuilder, FieldBuilder, WidgetBuilder},
    tr,
    widget::{
        ActionIcon, Column, Fa, Row, Tooltip,
        data_table::{DataTableCellRenderArgs, DataTableColumn, DataTableHeader},
    },
};
use pwt_macros::builder;

use crate::{tasks::format_optional_remote_upid, widget::RemoteSelector};

#[derive(PartialEq, Properties)]
#[builder]
pub struct RemoteTaskList {
    /// If given, shows only tasks of this remote
    #[prop_or_default]
    #[builder(IntoPropValue, into_prop_value)]
    remote: Option<AttrValue>,

    /// A filter parameter that cannot be changed, like `node` or `vmid` to show only the tasks of
    /// a node or a guest
    #[prop_or_default]
    #[builder(IntoPropValue, into_prop_value)]
    fixed_filter: Option<(String, String)>,
}

impl RemoteTaskList {
    pub fn new() -> Self {
        yew::props!(Self {})
    }
}

pub struct PbsRemoteTaskList {
    columns: Rc<Vec<DataTableHeader<TaskListItem>>>,
    upid: Option<(String, Option<i64>)>,
}

/// Returns the columns, without those that would show the same value in every row because of the
/// remote or the fixed filter.
fn columns(
    props: &RemoteTaskList,
    on_show_task: Callback<(String, Option<i64>)>,
) -> Rc<Vec<DataTableHeader<TaskListItem>>> {
    let mut columns = vec![
        DataTableColumn::new(tr!("Start Time"))
            .width("130px")
            .render(|item: &TaskListItem| render_epoch_short(item.starttime).into())
            .into(),
        DataTableColumn::new(tr!("End Time"))
            .width("130px")
            .render(|item: &TaskListItem| match item.endtime {
                Some(endtime) => render_epoch_short(endtime).into(),
                None => Row::new()
                    .class(JustifyContent::Center)
                    .with_child(Fa::new("").class("pwt-loading-icon"))
                    .into(),
            })
            .into(),
        DataTableColumn::new(tr!("User name"))
            .width("minmax(150px, 1fr)")
            .render(|item: &TaskListItem| {
                html! {&item.user}
            })
            .into(),
    ];
    if props.remote.is_none() {
        columns.push(
            DataTableColumn::new(tr!("Remote"))
                .width("minmax(150px, 1fr)")
                .render(
                    |item: &TaskListItem| match item.upid.parse::<RemoteUpid>() {
                        Ok(remote) => html! {remote.remote()},
                        Err(_) => html! {{"-"}},
                    },
                )
                .into(),
        );
    }
    if !matches!(&props.fixed_filter, Some((key, _)) if key == "node") {
        columns.push(
            DataTableColumn::new(tr!("Node"))
                .width("minmax(150px, 1fr)")
                .render(|item: &TaskListItem| {
                    html! {&item.node}
                })
                .into(),
        );
    }
    columns.extend([
        DataTableColumn::new(tr!("Description"))
            .flex(4)
            .render(move |item: &TaskListItem| {
                format_optional_remote_upid(&item.upid, false).into()
            })
            .into(),
        DataTableColumn::new(tr!("Status"))
            .width("minmax(200px, 1fr)")
            .render(|item: &TaskListItem| match item.status.as_deref() {
                Some("RUNNING") | None => Row::new()
                    .class(JustifyContent::Center)
                    .with_child(Fa::new("").class("pwt-loading-icon"))
                    .into(),
                Some(text) => html! {text},
            })
            .into(),
        // as in Proxmox VE, so that it is clear that a task can be opened
        DataTableColumn::new("")
            .width("30px")
            .justify("center")
            .render_cell(move |args: &mut DataTableCellRenderArgs<TaskListItem>| {
                // the icon has its own spacing and fills the column; the padding of a cell would
                // clip it
                args.add_class("pwt-px-0");
                let item = args.record();
                let task = (item.upid.clone(), item.endtime);
                let on_show_task = on_show_task.clone();
                Tooltip::new(
                    ActionIcon::new("fa fa-chevron-right")
                        .aria_label(tr!("Open Task"))
                        .on_activate(move |_| on_show_task.emit(task.clone())),
                )
                .tip(tr!("Open Task"))
                .into()
            })
            .into(),
    ]);
    Rc::new(columns)
}

impl Component for PbsRemoteTaskList {
    type Message = Option<(String, Option<i64>)>;
    type Properties = RemoteTaskList;

    fn create(ctx: &yew::Context<Self>) -> Self {
        Self {
            columns: columns(ctx.props(), ctx.link().callback(Some)),
            upid: None,
        }
    }

    fn update(&mut self, _ctx: &yew::Context<Self>, msg: Self::Message) -> bool {
        self.upid = msg;
        true
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();
        let task = self
            .upid
            .as_ref()
            .and_then(|(upid, endtime)| upid.parse::<RemoteUpid>().ok().map(|upid| (upid, endtime)))
            .map(|(remote_upid, endtime)| {
                let base_url = format!(
                    "/{}/remotes/{}/tasks",
                    remote_upid.remote_type(),
                    remote_upid.remote()
                );
                TaskViewer::new(remote_upid.to_string())
                    .endtime(endtime)
                    .base_url(base_url)
                    .on_close({
                        let link = ctx.link().clone();
                        move |_| link.send_message(None)
                    })
            });

        let refresh_task_url = if let Some(remote) = &props.remote {
            format!(
                "/remotes/tasks/refresh?remotes={}",
                percent_encode_component(remote)
            )
        } else {
            "/remotes/tasks/refresh".into()
        };

        let mut fixed_filters = Vec::new();
        if let Some(remote) = &props.remote {
            fixed_filters.push(("remote".to_string(), remote.to_string()));
        }
        if let Some((key, value)) = &props.fixed_filter {
            fixed_filters.push((key.clone(), value.clone()));
        }

        let mut task_list = Tasks::new()
            .base_url("/remotes/tasks/list")
            .refresh_task_url(refresh_task_url)
            .on_show_task({
                let link = ctx.link().clone();
                move |(upid_str, endtime)| link.send_message(Some((upid_str, endtime)))
            })
            .columns(self.columns.clone())
            .fixed_filters(fixed_filters);

        if props.remote.is_none() {
            task_list = task_list.extra_filter(
                tr!("Remote"),
                RemoteSelector::new().name("remote").placeholder(tr!("All")),
            );
        }

        Column::new()
            .class(FlexFit)
            .with_child(task_list)
            .with_optional_child(task)
            .into()
    }

    fn changed(&mut self, ctx: &yew::Context<Self>, old_props: &Self::Properties) -> bool {
        // the columns depend on the remote and the fixed filter
        if ctx.props() != old_props {
            self.columns = columns(ctx.props(), ctx.link().callback(Some));
        }
        true
    }
}

impl From<RemoteTaskList> for VNode {
    fn from(val: RemoteTaskList) -> Self {
        let comp = VComp::new::<PbsRemoteTaskList>(Rc::new(val), None);
        VNode::from(comp)
    }
}
