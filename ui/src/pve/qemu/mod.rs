mod overview;
use overview::QemuOverviewPanel;

use std::rc::Rc;

use yew::virtual_dom::{Key, VComp, VNode};

use proxmox_deb_version::Version;
use pwt::css::FlexFit;
use pwt::prelude::*;
use pwt::widget::{Button, Column, Container, MiniScrollMode, TabBarItem, TabPanel, Tooltip};
use pwt_macros::builder;

use proxmox_yew_comp::AclContext;
use proxmox_yew_comp::configuration::pve::{QemuHardwarePanel, QemuOptionsPanel};

use pdm_api_types::resource::{PveQemuResource, PveResource};
use pdm_api_types::{PRIV_SYS_CONSOLE, PRIV_SYS_MODIFY};

use crate::pve::guest_tags::GuestTags;
use crate::pve::notes::GuestNotes;
use crate::pve::utils::{render_console, render_qemu_name};
use crate::pve::{
    GuestInfo, GuestTools, GuestType, config_change_blocked, editable_properties,
    render_config_readonly_hint,
};
use crate::remotes::RemoteTaskList;
use crate::renderer::{render_label_shrinking_name, render_panel_title, render_title_row};
use crate::widget::SnapshotWindow;

#[derive(Clone, Debug, Properties, PartialEq)]
#[builder]
pub struct QemuPanel {
    remote: String,
    node: String,
    info: PveQemuResource,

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

impl QemuPanel {
    pub fn new(remote: String, node: String, info: PveQemuResource) -> Self {
        yew::props!(Self { remote, node, info })
    }
}

pub enum Msg {
    UpdateAcl(AclContext),
}

pub struct QemuPanelComp {
    acl: Option<AclContext>,
    _acl_handle: Option<ContextHandle<AclContext>>,
    editable_hardware: Rc<Vec<AttrValue>>,
    editable_options: Rc<Vec<AttrValue>>,
    editable_options_with_startup: Rc<Vec<AttrValue>>,
}

impl yew::Component for QemuPanelComp {
    type Message = Msg;
    type Properties = QemuPanel;

    fn create(ctx: &yew::Context<Self>) -> Self {
        const BASE_OPTIONS: &[&str] = &[
            "name",
            "onboot",
            "ostype",
            "localtime",
            "startdate",
            "agent",
            "protection",
        ];
        let (acl, acl_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .unzip();
        Self {
            acl,
            _acl_handle: acl_handle,
            editable_hardware: editable_properties(&["memory", "sockets"]),
            editable_options: editable_properties(BASE_OPTIONS),
            editable_options_with_startup: Rc::new(
                BASE_OPTIONS
                    .iter()
                    .copied()
                    .chain(std::iter::once("startup"))
                    .map(AttrValue::Static)
                    .collect(),
            ),
        }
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

        let guest = GuestInfo::new(GuestType::Qemu, props.info.vmid);
        let label = render_qemu_name(&props.info, false);
        let tags = GuestTags::new(
            props.remote.clone(),
            guest,
            label.clone(),
            props.info.tags.clone(),
            props.info.lock.clone(),
        );
        // a long name gives way, so that the type and the VMID around it stay visible
        let title = render_label_shrinking_name(
            tr! {"VM '{0}'", label},
            &props.info.name,
            &format!(" ({})", props.info.vmid),
        );
        let title = render_panel_title("desktop", title, None);

        let mut tabs = TabPanel::new()
            .router(true)
            .scroll_mode(MiniScrollMode::Arrow)
            .class(pwt::css::FlexFit)
            .title(title)
            .tool(GuestTools::new(
                props.remote.clone(),
                PveResource::Qemu(props.info.clone()),
            ))
            .tool(
                Tooltip::new(
                    // the icon alone, as in the resource lists, leaves room for the title
                    Button::new_icon("fa fa-external-link")
                        .aria_label(tr!("Open the web UI of VM '{0}'.", label))
                        .on_activate({
                            let link = ctx.link().clone();
                            let remote = props.remote.clone();
                            let node = props.node.clone();
                            let vmid = props.info.vmid;
                            move |_| {
                                let id = format!("qemu/{vmid}");
                                if let Some(url) =
                                    crate::get_deep_url(&link, &remote, Some(&node), &id)
                                {
                                    let _ = web_sys::window().unwrap().open_with_url(&url.href());
                                }
                            }
                        }),
                )
                .tip(tr!("Open the web UI of VM '{0}'.", label)),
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
                        QemuOverviewPanel::new(remote.clone(), node.clone(), info.clone()).into()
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
                    let editable_hardware = Rc::clone(&self.editable_hardware);
                    let may_edit_startup = self.acl.as_ref().is_some_and(|acl| {
                        acl.check_privs(&["resource", &props.remote], PRIV_SYS_MODIFY)
                    });
                    let editable_options = Rc::clone(if may_edit_startup {
                        &self.editable_options_with_startup
                    } else {
                        &self.editable_options
                    });
                    let config_hint = readonly_reason.clone().or_else(|| {
                        (!may_edit_startup).then(|| {
                            tr!(
                                "Changing the start/shutdown order requires the System.Modify privilege on remote '{0}'.",
                                props.remote
                            )
                        })
                    });
                    move |_| {
                        Container::new()
                            .class(FlexFit)
                            .with_child(
                                Column::new()
                                    .padding(4)
                                    .gap(2)
                                    .with_optional_child(
                                        config_hint.clone().map(render_config_readonly_hint),
                                    )
                                    .with_child(render_title_row(tr!("Hardware"), "desktop"))
                                    .with_child(html! {<hr/>})
                                    .with_child(
                                        QemuHardwarePanel::new(node.clone(), vmid)
                                            .pve_manager_version(pve_manager_version.clone())
                                            .readonly(readonly)
                                            .editable_properties(editable_hardware.clone())
                                            .remote(remote.clone()),
                                    )
                                    .with_child(
                                        render_title_row(tr!("Options"), "gear").margin_top(6),
                                    )
                                    .with_child(html! {<hr/>})
                                    .with_child(
                                        QemuOptionsPanel::new(node.clone(), vmid)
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
                    move |_| {
                        SnapshotWindow::new(
                            remote.clone(),
                            GuestInfo {
                                guest_type: GuestType::Qemu,
                                vmid,
                            },
                        )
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
                    .key("novnc")
                    .label(tr!("noVNC"))
                    .icon_class("fa fa-terminal"), // FIXME
                {
                    let remote = props.remote.clone();
                    let node = props.node.clone();
                    let version = props.pve_manager_version.clone();
                    let vmid = props.info.vmid;
                    move |_| {
                        render_console(may_open, version.as_ref(), &node, || {
                            let mut xtermjs = proxmox_yew_comp::XTermJs::new();
                            xtermjs.set_vnc(true);
                            xtermjs.set_node_name(node.clone());
                            xtermjs.set_console_type(proxmox_yew_comp::ConsoleType::RemotePveKVM(
                                remote.clone(),
                                vmid as u64,
                            ));
                            xtermjs.into()
                        })
                    }
                },
            );
            tabs.add_item_builder(
                TabBarItem::new()
                    .key("serial_console")
                    .label(tr!("xterm.js"))
                    .icon_class("fa fa-terminal"),
                {
                    let remote = props.remote.clone();
                    let node = props.node.clone();
                    let version = props.pve_manager_version.clone();
                    let vmid = props.info.vmid;
                    move |_| {
                        render_console(may_open, version.as_ref(), &node, || {
                            let mut xtermjs = proxmox_yew_comp::XTermJs::new();
                            xtermjs.set_node_name(node.clone());
                            xtermjs.set_console_type(proxmox_yew_comp::ConsoleType::RemotePveKVM(
                                remote.clone(),
                                vmid as u64,
                            ));
                            xtermjs.into()
                        })
                    }
                },
            );
        }
        tags.render_tab_panel(tabs)
    }
}

impl From<QemuPanel> for VNode {
    fn from(val: QemuPanel) -> Self {
        // Key by guest: the tab panel keeps visited tabs mounted, so reusing it for another guest
        // would carry over their state, like a loaded snapshot list, and retarget hidden consoles.
        let key = Key::from(val.info.id.as_str());
        VComp::new::<QemuPanelComp>(Rc::new(val), Some(key)).into()
    }
}
