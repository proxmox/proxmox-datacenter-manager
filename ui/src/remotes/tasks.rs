use std::rc::Rc;

use yew::{
    AttrValue, Callback, Component, Properties,
    context::ContextHandle,
    html,
    html::IntoPropValue,
    virtual_dom::{VComp, VNode},
};

use pbs_api_types::TaskListItem;
use pdm_api_types::{PRIV_RESOURCE_MODIFY, RemoteUpid};

use proxmox_yew_comp::{
    AclContext, TaskViewer, Tasks, percent_encoding::percent_encode_component,
    utils::render_epoch_short,
};

use pwt::{
    css::{FlexFit, JustifyContent},
    props::{ContainerBuilder, FieldBuilder, WidgetBuilder},
    tr,
    widget::{
        ActionIcon, Column, Fa, Row, Tooltip, VisibilityObserver,
        data_table::{DataTableCellRenderArgs, DataTableColumn, DataTableHeader},
    },
};
use pwt_macros::builder;

use crate::{RemoteList, tasks::format_optional_remote_upid, widget::RemoteSelector};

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

pub enum Msg {
    Visible(bool),
    ShowTask(Option<(String, Option<i64>)>),
    UpdateAcl(AclContext),
    /// The remote list changed, which decides with the privileges whether the list of all remotes
    /// may refresh the cache.
    RemotesChanged,
}

pub struct PbsRemoteTaskList {
    columns: Rc<Vec<DataTableHeader<TaskListItem>>>,
    upid: Option<(String, Option<i64>)>,
    visible: bool,
    reload_generation: u64,
    /// The folder page that shows the list, which limits it to the folder's subtree.
    folder: Option<String>,
    acl: AclContext,
    _acl_handle: ContextHandle<AclContext>,
    _remote_list_handle: Option<ContextHandle<RemoteList>>,
}

/// Returns the columns, without those that would show the same value in every row because of the
/// remote or the fixed filter.
///
/// The list of a remote, node or guest is in a panel next to the resource tree, which leaves the
/// columns about 455 pixels next to the scroll bar in a window 1280 pixels wide. There, the end
/// time and the user are hidden until shown from the column menu, and the status gets less room,
/// so that the description keeps some.
fn columns(
    props: &RemoteTaskList,
    on_show_task: Callback<(String, Option<i64>)>,
) -> Rc<Vec<DataTableHeader<TaskListItem>>> {
    let in_panel = props.remote.is_some();
    let mut columns = vec![
        DataTableColumn::new(tr!("Start Time"))
            .width("130px")
            .render(|item: &TaskListItem| render_epoch_short(item.starttime).into())
            .into(),
        DataTableColumn::new(tr!("End Time"))
            .width("130px")
            .hidden(in_panel)
            .render(|item: &TaskListItem| match item.endtime {
                Some(endtime) => render_epoch_short(endtime).into(),
                None => Row::new()
                    .class(JustifyContent::Center)
                    .with_child(Fa::new("").class("pwt-loading-icon"))
                    .into(),
            })
            .into(),
        DataTableColumn::new(tr!("User name"))
            .width("minmax(100px, 1fr)")
            .hidden(in_panel)
            .render(|item: &TaskListItem| {
                html! {&item.user}
            })
            .into(),
    ];
    if props.remote.is_none() {
        columns.push(
            DataTableColumn::new(tr!("Remote"))
                .width("minmax(100px, 1fr)")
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
                .width("minmax(80px, 1fr)")
                .render(|item: &TaskListItem| {
                    html! {&item.node}
                })
                .into(),
        );
    }
    columns.extend([
        DataTableColumn::new(tr!("Description"))
            .width("minmax(140px, 4fr)")
            .render(move |item: &TaskListItem| {
                format_optional_remote_upid(&item.upid, false).into()
            })
            .into(),
        DataTableColumn::new(tr!("Status"))
            .width(if in_panel {
                "minmax(70px, 1fr)"
            } else {
                "minmax(200px, 1fr)"
            })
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
    type Message = Msg;
    type Properties = RemoteTaskList;

    fn create(ctx: &yew::Context<Self>) -> Self {
        let link = ctx.link();
        let (acl, _acl_handle) = link
            .context(link.callback(Msg::UpdateAcl))
            .expect("acl context not present");
        let _remote_list_handle = link
            .context(link.callback(|_: RemoteList| Msg::RemotesChanged))
            .map(|(_, handle)| handle);
        Self {
            columns: columns(ctx.props(), link.callback(|task| Msg::ShowTask(Some(task)))),
            upid: None,
            // Tasks already loads on mount.
            visible: true,
            reload_generation: 0,
            folder: crate::folders::FolderScope::of(link),
            acl,
            _acl_handle,
            _remote_list_handle,
        }
    }

    fn update(&mut self, _ctx: &yew::Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::Visible(visible) => {
                let shown_again = visible && !self.visible;
                self.visible = visible;
                if !shown_again {
                    return false;
                }
                self.reload_generation += 1;
            }
            Msg::ShowTask(upid) => {
                if upid.is_none() && self.upid.is_some() {
                    self.reload_generation += 1;
                }
                self.upid = upid;
            }
            Msg::UpdateAcl(acl) => self.acl = acl,
            Msg::RemotesChanged => (),
        }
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
                        move |_| link.send_message(Msg::ShowTask(None))
                    })
            });

        // Refreshing the cache needs Resource.Modify on the remotes themselves. Without it, the
        // button only reloads the list.
        let refresh_task_url: Option<AttrValue> = match (&props.remote, self.folder.as_deref()) {
            (Some(remote), _)
                if self
                    .acl
                    .check_privs(&["resource", remote], PRIV_RESOURCE_MODIFY) =>
            {
                let remote = percent_encode_component(remote);
                Some(format!("/remotes/tasks/refresh?remotes={remote}").into())
            }
            (None, folder) if crate::may_refresh_remotes(ctx.link(), &self.acl, folder) => {
                Some(match folder {
                    Some(folder) => {
                        let folder = percent_encode_component(folder);
                        format!("/remotes/tasks/refresh?folder={folder}").into()
                    }
                    None => "/remotes/tasks/refresh".into(),
                })
            }
            _ => None,
        };

        let mut fixed_filters = Vec::new();
        if let Some(remote) = &props.remote {
            fixed_filters.push(("remote".to_string(), remote.to_string()));
        }
        if let Some((key, value)) = &props.fixed_filter {
            fixed_filters.push((key.clone(), value.clone()));
        }
        if let Some(folder) = &self.folder {
            fixed_filters.push(("folder".to_string(), folder.clone()));
        }

        let mut task_list = Tasks::new()
            .base_url("/remotes/tasks/list")
            .reload_generation(self.reload_generation)
            .refresh_task_url(refresh_task_url)
            .on_show_task({
                let link = ctx.link().clone();
                move |(upid_str, endtime)| {
                    link.send_message(Msg::ShowTask(Some((upid_str, endtime))))
                }
            })
            .columns(self.columns.clone())
            .fixed_filters(fixed_filters);

        if props.remote.is_none() && self.folder.is_none() {
            task_list = task_list.extra_filter(
                tr!("Remote"),
                RemoteSelector::new().name("remote").placeholder(tr!("All")),
            );
        }

        VisibilityObserver::new(
            Column::new()
                .class(FlexFit)
                .with_child(task_list)
                .with_optional_child(task),
            ctx.link().callback(Msg::Visible),
        )
        .into()
    }

    fn changed(&mut self, ctx: &yew::Context<Self>, old_props: &Self::Properties) -> bool {
        // the columns depend on the remote and the fixed filter
        if ctx.props() != old_props {
            let link = ctx.link();
            self.columns = columns(ctx.props(), link.callback(|task| Msg::ShowTask(Some(task))));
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
