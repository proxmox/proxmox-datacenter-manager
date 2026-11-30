use std::rc::Rc;

use gloo_utils::window;
use proxmox_deb_version::Version;
use proxmox_yew_comp::{AclContext, AptHistory, AptPackageManager, ConsoleType};
use yew::context::ContextHandle;
use yew::virtual_dom::{Key, VComp, VNode};

use pwt::{
    css::ColorScheme,
    prelude::*,
    props::WidgetBuilder,
    widget::{MiniScrollMode, TabBarItem, TabPanel},
};
use pwt_macros::builder;

use pdm_api_types::PRIV_SYS_CONSOLE;
use pdm_api_types::resource::{PveNodeResource, ResourceView};

mod overview;

use overview::PveNodeOverviewPanel;

use crate::pve::notes::NodeNotes;
use crate::pve::utils::{InlineConsole, render_console};
use crate::{
    get_deep_url,
    remotes::{RemoteNodePowerTools, RemoteTaskList, render_update_list},
    renderer::{render_panel_title, render_resource_extra_info},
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

struct PveNodePanelComp {
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
}

impl yew::Component for PveNodePanelComp {
    type Message = AclContext;
    type Properties = PveNodePanel;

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

    fn update(&mut self, _ctx: &yew::Context<Self>, acl_context: Self::Message) -> bool {
        self.acl_context = acl_context;
        true
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();

        let title = render_panel_title(
            "building",
            tr! {"Node '{0}'", props.node},
            render_resource_extra_info(ResourceView::PveNode(&props.info)),
        );

        TabPanel::new()
            .router(true)
            .scroll_mode(MiniScrollMode::Arrow)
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
                    move |_| NodeNotes::new(remote.clone(), node.clone()).into()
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
                    let acl = self.acl_context.clone();
                    move |_| {
                        render_update_list(&acl, &remote, &node, || {
                            let base_url = format!("/pve/remotes/{remote}/nodes/{node}/apt");
                            let task_base_url = format!("/pve/remotes/{remote}/tasks");
                            let sub_url =
                                format!("/pve/remotes/{remote}/nodes/{node}/subscription");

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
                    let may_open = self.acl_context.check_privs(
                        &["resource", &props.remote, "node", &props.node],
                        PRIV_SYS_CONSOLE,
                    );
                    move |_| {
                        render_console(may_open, version.as_ref(), &node, || {
                            html! {
                                <InlineConsole
                                    console_type={ConsoleType::RemotePveLoginShell(remote.clone())}
                                    node={node.clone()}
                                />
                            }
                        })
                    }
                },
            )
            .into()
    }
}
