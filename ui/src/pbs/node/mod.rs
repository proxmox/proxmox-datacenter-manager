use std::rc::Rc;

use proxmox_yew_comp::{AclContext, AptHistory, AptPackageManager};
use yew::{
    Context,
    context::ContextHandle,
    virtual_dom::{VComp, VNode},
};

use pwt::{
    css::{AlignItems, ColorScheme},
    prelude::*,
    props::{ContainerBuilder, WidgetBuilder},
    widget::{Fa, Row, TabBarItem, TabPanel},
};

pub(crate) mod overview;

use overview::PbsNodeOverviewPanel;

use crate::{
    get_deep_url_low_level,
    remotes::{RemoteNodePowerTools, RemoteTaskList, render_update_list},
};

#[derive(Clone, Debug, Eq, PartialEq, Properties)]
pub struct PbsNodePanel {
    /// The remote to show
    pub remote: String,
}

impl PbsNodePanel {
    pub fn new(remote: String) -> Self {
        yew::props!(Self { remote })
    }
}

impl From<PbsNodePanel> for VNode {
    fn from(val: PbsNodePanel) -> Self {
        VComp::new::<PbsNodePanelComp>(Rc::new(val), None).into()
    }
}

struct PbsNodePanelComp {
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
}

impl yew::Component for PbsNodePanelComp {
    type Message = AclContext;
    type Properties = PbsNodePanel;

    fn create(ctx: &yew::Context<Self>) -> Self {
        let (acl_context, _acl_context_handle) = ctx
            .link()
            .context(ctx.link().callback(|acl| acl))
            .expect("acl context not present");
        Self {
            acl_context,
            _acl_context_handle,
        }
    }

    fn update(&mut self, _ctx: &Context<Self>, acl_context: Self::Message) -> bool {
        self.acl_context = acl_context;
        true
    }

    fn changed(&mut self, ctx: &Context<Self>, old_props: &Self::Properties) -> bool {
        let props = ctx.props();

        props.remote != old_props.remote
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();

        let title: Html = Row::new()
            .gap(2)
            .class(AlignItems::Baseline)
            .with_child(Fa::new("building-o"))
            .with_child(tr!("Node"))
            .into();

        TabPanel::new()
            .router(true)
            .class(pwt::css::FlexFit)
            .title(title)
            .tool(html! {
                <RemoteNodePowerTools key={props.remote.clone()} remote={props.remote.clone()} />
            })
            .class(ColorScheme::Neutral)
            .with_item_builder(
                TabBarItem::new()
                    .key("overview")
                    .label(tr!("Overview"))
                    .icon_class("fa fa-tachometer"),
                {
                    let remote = props.remote.clone();
                    move |_| PbsNodeOverviewPanel::new(remote.clone()).into()
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("tasks_view")
                    .label(tr!("Tasks"))
                    .icon_class("fa fa-list"),
                {
                    let remote = props.remote.clone();
                    move |_| RemoteTaskList::new().remote(remote.clone()).into()
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("update_view")
                    .label(tr!("Updates"))
                    .icon_class("fa fa-refresh"),
                {
                    let remote = props.remote.clone();
                    let link = ctx.link().clone();
                    let acl = self.acl_context.clone();
                    move |_| {
                        render_update_list(&acl, &remote, "localhost", || {
                            let base_url = format!("/pbs/remotes/{remote}/nodes/localhost/apt");
                            let task_base_url = format!("/pbs/remotes/{remote}/tasks");
                            let sub_url =
                                format!("/pbs/remotes/{remote}/nodes/localhost/subscription");

                            AptPackageManager::new()
                                .base_url(base_url)
                                .task_base_url(task_base_url)
                                .subscription_url(sub_url)
                                .enable_upgrade(true)
                                .show_update_changelogs(true)
                                .on_upgrade({
                                    let remote = remote.clone();
                                    let link = link.clone();

                                    move |_| {
                                        let hash = "#pbsServerAdministration:updates";
                                        if let Some(url) =
                                            get_deep_url_low_level(&link, &remote, None, hash)
                                        {
                                            let _ = gloo_utils::window().open_with_url(&url.href());
                                        }
                                    }
                                })
                                .into()
                        })
                    }
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("update_history_view")
                    .label(tr!("Update History"))
                    .icon_class("fa fa-history"),
                {
                    let remote = props.remote.clone();
                    move |_| {
                        AptHistory::new()
                            .base_url(format!("/pbs/remotes/{remote}/nodes/localhost/apt"))
                            .enable_term_log(true)
                            .into()
                    }
                },
            )
            .into()
    }
}
