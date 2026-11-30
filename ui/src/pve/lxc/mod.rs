mod overview;
use overview::LxcOverviewPanel;
use proxmox_yew_comp::configuration::pve::{
    LxcDnsPanel, LxcNetworkPanel, LxcOptionsPanel, LxcResourcesPanel,
};
use proxmox_yew_comp::{AclContext, ConsoleType};

use std::rc::Rc;

use yew::virtual_dom::{Key, VComp, VNode};

use proxmox_deb_version::Version;
use pwt::css::FlexFit;
use pwt::prelude::*;
use pwt::widget::{Button, Column, Container, Fa, MiniScrollMode, TabBarItem, TabPanel, Tooltip};
use pwt_macros::builder;

use pdm_api_types::PRIV_SYS_CONSOLE;
use pdm_api_types::resource::{PveLxcResource, PveResource};

use crate::pve::guest_tags::GuestTags;
use crate::pve::notes::GuestNotes;
use crate::pve::utils::{InlineConsole, render_console, render_lxc_name};
use crate::pve::{
    GuestInfo, GuestTools, GuestType, config_change_blocked, editable_properties,
    render_config_readonly_hint,
};
use crate::remotes::RemoteTaskList;
use crate::renderer::{render_label_shrinking_name, render_panel_title, render_title_row};
use crate::widget::{SnapshotWindow, status_column};

#[derive(Clone, Debug, Properties, PartialEq)]
#[builder]
pub struct LxcPanel {
    remote: String,
    node: String,
    info: PveLxcResource,

    #[prop_or_default]
    #[builder]
    /// The nodes pve-manager version, used to feature gate some entries.
    pve_manager_version: Option<Version>,

    #[prop_or(60_000)]
    /// The interval for refreshing the rrd data
    pub rrd_interval: u32,

    #[prop_or(10_000)]
    /// The interval for refreshing the status data
    pub status_interval: u32,
}

impl LxcPanel {
    pub fn new(remote: String, node: String, info: PveLxcResource) -> Self {
        yew::props!(Self { remote, node, info })
    }
}

pub enum Msg {
    UpdateAcl(AclContext),
}

fn console_running(was_running: bool, status: &str) -> bool {
    match status {
        "running" => true,
        "stopped" => false,
        // A missing observation should neither open a terminal nor interrupt an existing one.
        _ => was_running,
    }
}

pub struct LxcPanelComp {
    console_running: bool,
    acl: Option<AclContext>,
    _acl_handle: Option<ContextHandle<AclContext>>,
    editable_resources: Rc<Vec<AttrValue>>,
    editable_dns: Rc<Vec<AttrValue>>,
    editable_options: Rc<Vec<AttrValue>>,
}

impl yew::Component for LxcPanelComp {
    type Message = Msg;
    type Properties = LxcPanel;

    fn create(ctx: &yew::Context<Self>) -> Self {
        let (acl, acl_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .unzip();
        Self {
            console_running: console_running(false, &ctx.props().info.status),
            acl,
            _acl_handle: acl_handle,
            editable_resources: editable_properties(&["memory", "swap", "cores"]),
            editable_dns: editable_properties(&["hostname"]),
            editable_options: editable_properties(&[
                "onboot",
                "startup",
                "console",
                "tty",
                "cmode",
                "protection",
            ]),
        }
    }

    fn changed(&mut self, ctx: &Context<Self>, _old: &Self::Properties) -> bool {
        self.console_running = console_running(self.console_running, &ctx.props().info.status);
        true
    }

    fn update(&mut self, _ctx: &yew::Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::UpdateAcl(acl) => {
                self.acl = Some(acl);
                true
            }
        }
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();
        let readonly_reason = config_change_blocked(
            self.acl.as_ref(),
            &props.remote,
            props.info.vmid,
            props.info.lock.as_deref(),
        );
        let readonly = readonly_reason.is_some();

        let guest = GuestInfo::new(GuestType::Lxc, props.info.vmid);
        let label = render_lxc_name(&props.info, false);
        let tags = GuestTags::new(
            props.remote.clone(),
            guest,
            label.clone(),
            props.info.tags.clone(),
            props.info.lock.clone(),
        );
        // a long name gives way, so that the type and the VMID around it stay visible
        let title = render_label_shrinking_name(
            tr! {"CT '{0}'", label},
            &props.info.name,
            &format!(" ({})", props.info.vmid),
        );
        let title = render_panel_title("cube", title, None);

        let mut tabs = TabPanel::new()
            .router(true)
            .scroll_mode(MiniScrollMode::Arrow)
            .class(pwt::css::FlexFit)
            .title(title)
            .tool(GuestTools::new(
                props.remote.clone(),
                PveResource::Lxc(props.info.clone()),
            ))
            .tool(
                Tooltip::new(
                    // the icon alone, as in the resource lists, leaves room for the title
                    Button::new_icon("fa fa-external-link")
                        .aria_label(tr!("Open the web UI of container '{0}'.", label))
                        .on_activate({
                            let link = ctx.link().clone();
                            let remote = props.remote.clone();
                            let node = props.node.clone();
                            let vmid = props.info.vmid;
                            move |_| {
                                let id = format!("lxc/{vmid}");
                                if let Some(url) =
                                    crate::get_deep_url(&link, &remote, Some(&node), &id)
                                {
                                    let _ = web_sys::window().unwrap().open_with_url(&url.href());
                                }
                            }
                        }),
                )
                .tip(tr!("Open the web UI of container '{0}'.", label)),
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("status_view")
                    .label(tr!("Overview"))
                    .icon_class("fa fa-tachometer"),
                {
                    let remote = props.remote.clone();
                    let node = props.node.clone();
                    let info = props.info.clone();
                    move |_| {
                        LxcOverviewPanel::new(remote.clone(), node.clone(), info.clone()).into()
                    }
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("notes_view")
                    .label(tr!("Notes"))
                    .icon_class("fa fa-sticky-note-o"),
                {
                    let remote = props.remote.clone();
                    let lock = props.info.lock.clone();
                    move |_| GuestNotes::new(remote.clone(), guest, lock.clone()).into()
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("config")
                    .label(tr!("Config"))
                    .icon_class("fa fa-file-text-o"),
                {
                    let remote = props.remote.clone();
                    let node = props.node.clone();
                    let vmid = props.info.vmid;
                    let pve_manager_version = props.pve_manager_version.clone();
                    let editable_resources = Rc::clone(&self.editable_resources);
                    let editable_dns = Rc::clone(&self.editable_dns);
                    let editable_options = Rc::clone(&self.editable_options);
                    let readonly_reason = readonly_reason.clone();
                    move |_| {
                        Container::new()
                            .class(FlexFit)
                            .class("pdm-guest-config")
                            .with_child(
                                Column::new()
                                    .padding(4)
                                    .gap(2)
                                    .with_optional_child(
                                        readonly_reason.clone().map(render_config_readonly_hint),
                                    )
                                    .with_child(render_title_row(tr!("Resources"), "cube"))
                                    .with_child(html! {<hr/>})
                                    .with_child(
                                        LxcResourcesPanel::new(node.clone(), vmid)
                                            .pve_manager_version(pve_manager_version.clone())
                                            .readonly(readonly)
                                            .editable_properties(editable_resources.clone())
                                            .remote(remote.clone()),
                                    )
                                    .with_child(
                                        render_title_row(tr!("Network"), "exchange").margin_top(6),
                                    )
                                    .with_child(html! {<hr/>})
                                    .with_child(
                                        LxcNetworkPanel::new(node.clone(), vmid)
                                            .pve_manager_version(pve_manager_version.clone())
                                            .readonly(true)
                                            .remote(remote.clone()),
                                    )
                                    .with_child(render_title_row(tr!("DNS"), "globe").margin_top(6))
                                    .with_child(html! {<hr/>})
                                    .with_child(
                                        LxcDnsPanel::new(node.clone(), vmid)
                                            .pve_manager_version(pve_manager_version.clone())
                                            .readonly(readonly)
                                            .editable_properties(editable_dns.clone())
                                            .remote(remote.clone()),
                                    )
                                    .with_child(
                                        render_title_row(tr!("Options"), "gear").margin_top(6),
                                    )
                                    .with_child(html! {<hr/>})
                                    .with_child(
                                        LxcOptionsPanel::new(node.clone(), vmid)
                                            .pve_manager_version(pve_manager_version.clone())
                                            .readonly(readonly)
                                            .editable_properties(editable_options.clone())
                                            .remote(remote.clone()),
                                    ),
                            )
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
                    let vmid = props.info.vmid;
                    move |_| {
                        RemoteTaskList::new()
                            .remote(remote.clone())
                            .fixed_filter(("vmid".to_string(), vmid.to_string()))
                            .into()
                    }
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("snapshots")
                    .label(tr!("Snapshots"))
                    .icon_class("fa fa-history"),
                {
                    let remote = props.remote.clone();
                    let vmid = props.info.vmid;
                    let template = props.info.template;
                    move |_| {
                        SnapshotWindow::new(
                            remote.clone(),
                            GuestInfo {
                                guest_type: GuestType::Lxc,
                                vmid,
                            },
                        )
                        .template(template)
                        .into()
                    }
                },
            );
        // a template cannot run, so like Proxmox VE, offer no console for it
        if !props.info.template {
            let may_open = self.acl.as_ref().is_some_and(|acl| {
                acl.check_privs(
                    &[
                        "resource",
                        &props.remote,
                        "guest",
                        &props.info.vmid.to_string(),
                    ],
                    PRIV_SYS_CONSOLE,
                )
            });
            tabs.add_item_builder(
                TabBarItem::new()
                    .key("console")
                    .label(tr!("Console"))
                    .icon_class("fa fa-terminal"),
                {
                    let remote = props.remote.clone();
                    let node = props.node.clone();
                    let version = props.pve_manager_version.clone();
                    let running = self.console_running;
                    let stopped = props.info.status == "stopped";
                    let vmid = props.info.vmid;
                    move |_| {
                        render_console(may_open, version.as_ref(), &node, || {
                            if !running {
                                let text = if stopped {
                                    tr!("Container is stopped")
                                } else {
                                    tr!("Container status unknown")
                                };
                                return status_column(Fa::new("terminal"), text).into();
                            }
                            html! {
                                <InlineConsole
                                    console_type={ConsoleType::RemotePveLXC(remote.clone(), vmid as u64)}
                                    node={node.clone()}
                                />
                            }
                        })
                    }
                },
            );
        }
        tags.render_tab_panel(tabs)
    }
}

impl From<LxcPanel> for VNode {
    fn from(val: LxcPanel) -> Self {
        // Key by guest: the tab panel keeps visited tabs mounted, so reusing it for another guest
        // would carry over their state, like a loaded snapshot list, and retarget a hidden shell.
        let key = Key::from(val.info.id.as_str());
        VComp::new::<LxcPanelComp>(Rc::new(val), Some(key)).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_console_only_on_confirmed_start() {
        let mut running = true;
        for (status, expected) in [
            ("stopped", false),
            ("", false),
            ("running", true),
            ("running", true),
            ("unknown", true),
        ] {
            running = console_running(running, status);
            assert_eq!(running, expected, "{status:?}");
        }
    }
}
