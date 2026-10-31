use std::rc::Rc;

use gloo_utils::window;
use proxmox_deb_version::Version;
use proxmox_yew_comp::{AptHistory, AptPackageManager, ConsoleType, NotesView, XTermJs};
use yew::virtual_dom::{Key, VComp, VNode};

use pwt::{
    css::{AlignItems, ColorScheme},
    prelude::*,
    props::{ContainerBuilder, WidgetBuilder},
    widget::{Fa, Row, TabBarItem, TabPanel},
};
use pwt_macros::builder;

use pdm_api_types::resource::{PveNodeResource, ResourceView};

mod overview;

use overview::PveNodeOverviewPanel;

use crate::pve::utils::render_console;
use crate::{
    get_deep_url,
    remotes::{RemoteNodePowerTools, RemoteTaskList},
    renderer::render_resource_extra_info,
};

#[derive(Clone, Debug, PartialEq, Properties)]
#[builder]
pub struct PveNodePanel {
    /// The remote to show
    pub remote: String,

    /// The node to show
    pub node: String,

    info: PveNodeResource,

    #[prop_or_default]
    #[builder]
    /// The nodes pve-manager version, used to feature gate some entries.
    pve_manager_version: Option<Version>,
}

impl PveNodePanel {
    pub fn new(remote: String, node: String, info: PveNodeResource) -> Self {
        yew::props!(Self { remote, node, info })
    }
}

impl From<PveNodePanel> for VNode {
    fn from(val: PveNodePanel) -> Self {
        // Key by node: the tab panel keeps visited tabs mounted, so reusing it for another node
        // would carry over their state, like loaded notes, and retarget a hidden shell.
        let key = Key::from(val.info.id.as_str());
        VComp::new::<PveNodePanelComp>(Rc::new(val), Some(key)).into()
    }
}

struct PveNodePanelComp;

impl yew::Component for PveNodePanelComp {
    type Message = ();
    type Properties = PveNodePanel;

    fn create(_ctx: &yew::Context<Self>) -> Self {
        Self
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();

        let title: Html = Row::new()
            .gap(2)
            .class(AlignItems::Baseline)
            .with_child(Fa::new("building"))
            .with_child(tr! {"Node '{0}'", props.node})
            .with_optional_child(render_resource_extra_info(ResourceView::PveNode(
                &props.info,
            )))
            .into();

        TabPanel::new()
            .router(true)
            .class(pwt::css::FlexFit)
            .title(title)
            .tool(html! {
                <RemoteNodePowerTools
                    remote={props.remote.clone()}
                    node={Some(AttrValue::from(props.node.clone()))}
                    offline={!matches!(props.info.status.as_str(), "online" | "unknown")}
                />
            })
            .class(ColorScheme::Neutral)
            .with_item_builder(
                TabBarItem::new()
                    .key("status_view")
                    .label(tr!("Overview"))
                    .icon_class("fa fa-tachometer"),
                {
                    let remote = props.remote.clone();
                    let node = props.node.clone();
                    move |_| PveNodeOverviewPanel::new(remote.clone(), node.clone()).into()
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("notes_view")
                    .label(tr!("Notes"))
                    .icon_class("fa fa-sticky-note-o"),
                {
                    let remote = props.remote.clone();
                    let node = props.node.clone();
                    move |_| {
                        NotesView::edit_property(
                            format!("/pve/remotes/{remote}/nodes/{node}/config"),
                            "description",
                        )
                        .on_submit(None)
                        .into()
                    }
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("tasks_view")
                    .label(tr!("Tasks"))
                    .icon_class("fa fa-list"),
                {
                    let remote = props.remote.clone();
                    let node = props.node.clone();
                    move |_| {
                        RemoteTaskList::new()
                            .remote(remote.clone())
                            .fixed_filter(("node".to_string(), node.clone()))
                            .into()
                    }
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("update_view")
                    .label(tr!("Updates"))
                    .icon_class("fa fa-refresh"),
                {
                    let remote = props.remote.clone();
                    let node = props.node.clone();
                    let link = ctx.link().clone();
                    move |_| {
                        let base_url = format!("/pve/remotes/{remote}/nodes/{node}/apt");
                        let task_base_url = format!("/pve/remotes/{remote}/tasks");
                        let sub_url = format!("/pve/remotes/{remote}/nodes/{node}/subscription");

                        AptPackageManager::new()
                            .base_url(base_url)
                            .task_base_url(task_base_url)
                            .subscription_url(sub_url)
                            .enable_upgrade(true)
                            .show_update_changelogs(true)
                            .on_upgrade({
                                let remote = remote.clone();
                                let link = link.clone();
                                let id = format!("node/{}::apt", node);
                                move |_| {
                                    if let Some(url) = get_deep_url(&link, &remote, None, &id) {
                                        let _ = window().open_with_url(&url.href());
                                    }
                                }
                            })
                            .into()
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
                    let node = props.node.clone();
                    move |_| {
                        AptHistory::new()
                            .base_url(format!("/pve/remotes/{remote}/nodes/{node}/apt"))
                            .enable_term_log(true)
                            .into()
                    }
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("shell_view")
                    .label(tr!("Shell"))
                    .icon_class("fa fa-terminal"),
                {
                    let remote = props.remote.clone();
                    let node = props.node.clone();
                    let version = props.pve_manager_version.clone();
                    move |_| {
                        render_console(version.as_ref(), &node, || {
                            let mut xtermjs = XTermJs::new();
                            xtermjs.set_node_name(node.clone());
                            xtermjs
                                .set_console_type(ConsoleType::RemotePveLoginShell(remote.clone()));
                            xtermjs.into()
                        })
                    }
                },
            )
            .into()
    }
}
