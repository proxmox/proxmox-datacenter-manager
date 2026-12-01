use std::{collections::BTreeMap, fmt::Display, rc::Rc};

use anyhow::bail;
use gloo_utils::window;
use serde::{Deserialize, Serialize};
use yew::{
    html::IntoEventCallback,
    prelude::Html,
    virtual_dom::{VComp, VNode},
};

use pwt::prelude::*;

use pwt::css::{AlignItems, ColorScheme, FlexFit, FontColor, JustifyContent};
use pwt::props::{ContainerBuilder, WidgetBuilder};
use pwt::state::NavigationContainer;
use pwt::widget::form::Checkbox;
use pwt::widget::menu::{Menu, MenuButton, MenuEntry, MenuEvent, MenuItem};
use pwt::widget::{
    ActionIcon, Button, Column, Container, Fa, MessageBox, MessageBoxButtons, Panel, Row, Tooltip,
};

use proxmox_yew_comp::{
    AclContext, BulkGuestAction, LoadableComponent, LoadableComponentContext,
    LoadableComponentMaster, LoadableComponentScopeExt, LoadableComponentState,
};

use proxmox_client::Error;

use pdm_api_types::{
    PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MANAGE, PRIV_RESOURCE_MIGRATE, PRIV_RESOURCE_MODIFY,
    PRIV_RESOURCE_POWER_MANAGEMENT, PRIV_SYS_CONSOLE, RemoteUpid,
    remote_updates::RemoteUpdateSummary,
    remotes::RemoteType,
    resource::{AsResourceView, PveResource, ResourceType, ResourceView},
};
use pdm_ui_shared::guest_actions::NotPossible;
pub use pdm_ui_shared::guest_actions::{PowerAction, guest_status, is_ha_managed};
use proxmox_deb_version::Version;

use crate::folders::RemoteFolder;
use crate::remotes::RemoteCertCheck;
use crate::renderer::{lines, remote_icon};
use crate::{LoadResult, extract_package_version, get_deep_url, get_remote, remote_is_cluster};

mod guest_tools;
pub use guest_tools::GuestTools;

mod guest_tags;
pub mod lxc;
pub mod node;
mod notes;
pub mod qemu;
pub mod remote;
pub mod remote_overview;
pub mod storage;
pub mod utils;

mod tree;
use tree::PveTreeNode;

#[derive(Debug, Eq, PartialEq, Properties)]
pub struct PveRemote {
    remote: String,
}

impl PveRemote {
    pub fn new(remote: String) -> Self {
        yew::props!(Self { remote })
    }
}

impl From<PveRemote> for VNode {
    fn from(val: PveRemote) -> Self {
        VComp::new::<LoadableComponentMaster<PveRemoteComp>>(Rc::new(val), None).into()
    }
}

/// The actions that Proxmox VE groups under the shutdown action of a guest, in its order.
pub fn shutdown_menu_actions(guest_type: GuestType) -> &'static [PowerAction] {
    match guest_type {
        GuestType::Qemu => &[
            PowerAction::Reboot,
            PowerAction::Pause,
            PowerAction::Hibernate,
            PowerAction::Stop,
            PowerAction::Reset,
        ],
        GuestType::Lxc => &[PowerAction::Reboot, PowerAction::Stop],
    }
}

/// The action that the main part of the shutdown split button of a guest runs: a shutdown, or, if
/// only the status of the guest does not allow one, as for a paused VM, the first action of
/// [`shutdown_menu_actions`] that the user can trigger, like a stop. `None` if the button only
/// opens its menu.
pub fn shutdown_button_action(
    guest: &ResourceView,
    may: impl Fn(PowerAction) -> bool,
) -> Option<PowerAction> {
    shutdown_for_status(guest).filter(|action| action.is_enabled(guest, may(*action)))
}

/// The action that a shutdown stands for in the status of the guest: a shutdown, or the first
/// action of [`shutdown_menu_actions`] that the status allows, like a stop of a paused VM.
fn shutdown_for_status(guest: &ResourceView) -> Option<PowerAction> {
    std::iter::once(&PowerAction::Shutdown)
        .chain(shutdown_menu_actions(guest.guest_type()?.into()))
        .find(|action| action.applies_to(guest))
        .copied()
}

/// The one power action that a guest row offers, by the status of the guest: a start or resume
/// where the status allows one, else what a shutdown stands for, see [`shutdown_button_action`],
/// like a stop of a guest in an error state. `None` for templates.
pub fn power_button_action(guest: &ResourceView) -> Option<PowerAction> {
    let start = PowerAction::start_or_resume(guest);
    if start.applies_to(guest) {
        return Some(start);
    }
    shutdown_for_status(guest)
}

/// The power actions that apply to the status of the guest besides its [`power_button_action`], in
/// the order of the shutdown menu of Proxmox VE.
pub fn menu_power_actions(guest: &ResourceView) -> Vec<PowerAction> {
    let Some(guest_type) = guest.guest_type() else {
        return Vec::new();
    };
    let button = power_button_action(guest);
    std::iter::once(&PowerAction::Shutdown)
        .chain(shutdown_menu_actions(guest_type.into()))
        .filter(|action| Some(**action) != button && action.applies_to(guest))
        .copied()
        .collect()
}

/// Web interface helpers for [`PowerAction`].
pub trait PowerActionExt {
    fn privilege(&self) -> u64;
    fn is_enabled(&self, guest: &ResourceView, may_manage: bool) -> bool;
    fn blocked_by(&self, guest: &ResourceView, may_manage: bool) -> Option<String>;
    fn unavailable_reason(&self, guest: &ResourceView, may_manage: bool) -> Option<String>;
    fn label(&self) -> String;
    fn icon_class(&self) -> &'static str;
    fn tip(&self, blocked: Option<String>) -> Vec<String>;
    fn icon(
        &self,
        guest: &ResourceView,
        may_manage: bool,
        on_activate: impl IntoEventCallback<yew::Event>,
    ) -> Tooltip;
    fn button(
        &self,
        guest: &ResourceView,
        may_manage: bool,
        on_activate: impl IntoEventCallback<MouseEvent>,
    ) -> Html;
    fn menu_item(
        &self,
        guest: &ResourceView,
        may_manage: bool,
        on_select: impl IntoEventCallback<MenuEvent>,
    ) -> MenuEntry;
    #[allow(async_fn_in_trait)]
    async fn run(
        self,
        remote: &str,
        node: &str,
        guest: GuestInfo,
        overrule_shutdown: bool,
    ) -> Result<RemoteUpid, anyhow::Error>;
}

impl PowerActionExt for PowerAction {
    fn privilege(&self) -> u64 {
        match self {
            Self::Start | Self::Shutdown | Self::Reboot | Self::Stop => {
                PRIV_RESOURCE_POWER_MANAGEMENT
            }
            Self::Pause | Self::Hibernate | Self::Reset | Self::Resume => PRIV_RESOURCE_MANAGE,
        }
    }

    /// Returns whether the user can trigger this action on the guest now.
    fn is_enabled(&self, guest: &ResourceView, may_manage: bool) -> bool {
        self.blocked_by(guest, may_manage).is_none() && self.is_possible(guest)
    }

    /// Returns what keeps this action from the guest apart from its run state: a missing privilege,
    /// or HA for a hibernation, which Proxmox VE refuses for guests managed by HA.
    fn blocked_by(&self, guest: &ResourceView, may_manage: bool) -> Option<String> {
        let missing_privilege =
            (!may_manage).then(|| pdm_api_types::privs_to_priv_names(self.privilege())[0]);
        blocked_reason(missing_privilege, None).or_else(|| {
            (*self == PowerAction::Hibernate && is_ha_managed(guest))
                .then(|| tr!("Not possible for guests managed by HA"))
        })
    }

    /// Returns why the user cannot trigger this action on the guest now: the guest is a template or
    /// of a type without the action, a missing privilege or HA blocks it ([`Self::blocked_by`]),
    /// or the status of the guest does not allow it.
    fn unavailable_reason(&self, guest: &ResourceView, may_manage: bool) -> Option<String> {
        let blocked = self.blocked_by(guest, may_manage);
        let reason = match (self.not_possible(guest), blocked) {
            (None, None) => return None,
            (Some(NotPossible::Template), _) => tr!("Not possible for templates"),
            (Some(NotPossible::Container), _) => tr!("Not possible for containers"),
            (_, Some(reason)) => reason,
            (Some(NotPossible::Status(status)), None) => {
                tr!(
                    "Not possible in status '{0}'",
                    utils::guest_status_label(status)
                )
            }
            // `blocked_by` already covers HA on Hibernate
            (Some(NotPossible::HaManaged), None) => return None,
        };
        Some(reason)
    }

    fn label(&self) -> String {
        match self {
            PowerAction::Start => tr!("Start"),
            PowerAction::Shutdown => tr!("Shutdown"),
            PowerAction::Stop => tr!("Stop"),
            PowerAction::Reboot => tr!("Reboot"),
            PowerAction::Reset => tr!("Reset"),
            PowerAction::Pause => tr!("Pause"),
            PowerAction::Hibernate => tr!("Hibernate"),
            PowerAction::Resume => tr!("Resume"),
        }
    }

    fn icon_class(&self) -> &'static str {
        match self {
            PowerAction::Start | PowerAction::Resume => "fa fa-fw fa-play",
            PowerAction::Shutdown => "fa fa-fw fa-power-off",
            PowerAction::Stop => "fa fa-fw fa-stop",
            PowerAction::Reboot => "fa fa-fw fa-refresh",
            PowerAction::Reset => "fa fa-fw fa-bolt",
            PowerAction::Pause => "fa fa-fw fa-pause",
            PowerAction::Hibernate => "fa fa-fw fa-download",
        }
    }

    /// Returns the lines of the tooltip of this action: what it does, if its label needs that, and
    /// why it is not available.
    fn tip(&self, reason: Option<String>) -> Vec<String> {
        // Proxmox VE explains the term, which is easily taken for a pause
        let description = (*self == PowerAction::Hibernate).then(|| tr!("Suspend to disk"));
        description.into_iter().chain(reason).collect()
    }

    /// An icon that triggers this action on the guest. It is disabled if the guest does not allow
    /// the action or the user may not manage the guest, and its tooltip then tells why, like the
    /// status of the guest, HA or a missing privilege.
    fn icon(
        &self,
        guest: &ResourceView,
        may_manage: bool,
        on_activate: impl IntoEventCallback<yew::Event>,
    ) -> Tooltip {
        let scheme = match self {
            PowerAction::Start => ColorScheme::Success,
            PowerAction::Resume
            | PowerAction::Reboot
            | PowerAction::Pause
            | PowerAction::Hibernate => ColorScheme::Warning,
            PowerAction::Shutdown | PowerAction::Stop | PowerAction::Reset => ColorScheme::Error,
        };
        let enabled = self.is_enabled(guest, may_manage);
        action_tooltip(
            ActionIcon::new(self.icon_class())
                .disabled(!enabled)
                .class(enabled.then_some(scheme))
                .on_activate(on_activate),
            self.label(),
            self.unavailable_reason(guest, may_manage),
        )
    }

    /// A button with the label of this action, disabled like [`Self::icon`].
    fn button(
        &self,
        guest: &ResourceView,
        may_manage: bool,
        on_activate: impl IntoEventCallback<MouseEvent>,
    ) -> Html {
        let button = Button::new(self.label())
            .icon_class(self.icon_class())
            .disabled(!self.is_enabled(guest, may_manage))
            .on_activate(on_activate);
        let tip = self.tip(self.unavailable_reason(guest, may_manage));
        if tip.is_empty() {
            return button.into();
        }
        Tooltip::new(button).rich_tip(lines(tip)).into()
    }

    /// A menu entry for this action, disabled like [`Self::icon`].
    fn menu_item(
        &self,
        guest: &ResourceView,
        may_manage: bool,
        on_select: impl IntoEventCallback<MenuEvent>,
    ) -> MenuEntry {
        menu_entry(
            MenuItem::new(self.label())
                .icon_class(self.icon_class())
                .disabled(!self.is_enabled(guest, may_manage))
                .on_select(on_select),
            self.tip(self.unavailable_reason(guest, may_manage)),
        )
    }

    /// Runs this action on the guest on `node` of `remote` and returns its task.
    async fn run(
        self,
        remote: &str,
        node: &str,
        guest: GuestInfo,
        overrule_shutdown: bool,
    ) -> Result<RemoteUpid, anyhow::Error> {
        let client = crate::pdm_client();
        let node = Some(node);
        let vmid = guest.vmid;
        let upid = match (guest.guest_type, self) {
            (GuestType::Qemu, PowerAction::Start) => {
                client.pve_qemu_start(remote, node, vmid).await?
            }
            (GuestType::Qemu, PowerAction::Shutdown) => {
                client.pve_qemu_shutdown(remote, node, vmid).await?
            }
            (GuestType::Qemu, PowerAction::Stop) => {
                let overrule_shutdown = overrule_shutdown.then_some(true);
                client
                    .pve_qemu_stop(remote, node, vmid, overrule_shutdown)
                    .await?
            }
            (GuestType::Qemu, PowerAction::Reboot) => {
                client.pve_qemu_reboot(remote, node, vmid).await?
            }
            (GuestType::Qemu, PowerAction::Reset) => {
                client.pve_qemu_reset(remote, node, vmid).await?
            }
            (GuestType::Qemu, PowerAction::Pause) => {
                client.pve_qemu_suspend(remote, node, vmid, false).await?
            }
            (GuestType::Qemu, PowerAction::Hibernate) => {
                client.pve_qemu_suspend(remote, node, vmid, true).await?
            }
            (GuestType::Qemu, PowerAction::Resume) => {
                client.pve_qemu_resume(remote, node, vmid).await?
            }
            (GuestType::Lxc, PowerAction::Start) => {
                client.pve_lxc_start(remote, node, vmid).await?
            }
            (GuestType::Lxc, PowerAction::Shutdown) => {
                client.pve_lxc_shutdown(remote, node, vmid).await?
            }
            (GuestType::Lxc, PowerAction::Stop) => {
                let overrule_shutdown = overrule_shutdown.then_some(true);
                client
                    .pve_lxc_stop(remote, node, vmid, overrule_shutdown)
                    .await?
            }
            (GuestType::Lxc, PowerAction::Reboot) => {
                client.pve_lxc_reboot(remote, node, vmid).await?
            }
            // never offered, the API has no such action for containers
            (
                GuestType::Lxc,
                PowerAction::Reset
                | PowerAction::Pause
                | PowerAction::Hibernate
                | PowerAction::Resume,
            ) => {
                bail!("not available for containers")
            }
        };
        Ok(upid)
    }
}

/// Returns why a guest action is blocked by something other than the guest state: a privilege the
/// user lacks, or else a config lock of the guest.
pub fn blocked_reason(missing_privilege: Option<&str>, lock: Option<&str>) -> Option<String> {
    match (missing_privilege, lock) {
        (Some(privilege), _) => Some(tr!("Requires the {0} privilege", privilege)),
        (None, Some(lock)) => Some(tr!("Config locked ({0})", lock)),
        (None, None) => None,
    }
}

/// A menu entry with a label and icon, and the lines of its tooltip, which tell what it does or why
/// it is disabled.
fn menu_entry(mut item: MenuItem, tip: impl IntoIterator<Item = String>) -> MenuEntry {
    let tip: Vec<String> = tip.into_iter().collect();
    if !tip.is_empty() {
        // Keep the tooltip outside the dimmed row. Enabled items need the menu's select handler.
        if item.disabled {
            return MenuEntry::Component(
                Tooltip::new(Html::from(item))
                    .class("pdm-guest-menu-tip")
                    .rich_tip(lines(tip))
                    .into(),
            );
        }
        item.text = html! {<span title={tip.join("\n")}>{item.text}</span>};
    }
    item.into()
}

/// The bulk action menu. A disabled action tells why in a tooltip that stays readable, like the
/// actions of a single guest.
pub(crate) fn bulk_action_menu(
    on_action: impl Into<Callback<BulkGuestAction>>,
    disabled_reason: impl Fn(BulkGuestAction) -> Option<String>,
) -> Menu {
    let on_action = on_action.into();
    Menu::new().items(BulkGuestAction::ALL.into_iter().map(|action| {
        let reason = disabled_reason(action);
        let on_action = on_action.clone();
        let item = MenuItem::new(action.title())
            .icon_class(action.icon_class())
            .disabled(reason.is_some())
            .on_select(move |_| on_action.emit(action));
        menu_entry(item, reason)
    }))
}

/// Wraps an action icon with its label as accessible name and tooltip, adding the reason to the
/// tooltip if the action is blocked.
pub fn action_tooltip(icon: ActionIcon, label: String, blocked: Option<String>) -> Tooltip {
    let tooltip = Tooltip::new(icon.aria_label(label.clone()));
    match blocked {
        Some(reason) => tooltip.rich_tip(lines([label, reason])),
        None => tooltip.tip(label),
    }
}
/// The menu with the [`shutdown_menu_actions`] of a guest, calling `on_action` with the selected
/// one.
pub fn shutdown_menu(
    guest: &ResourceView,
    may: impl Fn(PowerAction) -> bool,
    on_action: Callback<PowerAction>,
) -> Menu {
    let actions = guest
        .guest_type()
        .map(|guest_type| shutdown_menu_actions(guest_type.into()))
        .unwrap_or_default();
    Menu::new().items(actions.iter().map(|&action| {
        let on_action = on_action.clone();
        action.menu_item(guest, may(action), move |_| on_action.emit(action))
    }))
}

/// The entries of [`menu_power_actions`] of a guest in two groups: the actions that end, pause or
/// restart the guest in an orderly way, then a stop and a reset, which may lose data.
pub fn power_menu_entries(
    guest: &ResourceView,
    may: impl Fn(PowerAction) -> bool,
    on_action: &Callback<PowerAction>,
) -> [Vec<MenuEntry>; 2] {
    let mut groups = [Vec::new(), Vec::new()];
    for action in menu_power_actions(guest) {
        let may_lose_data = matches!(action, PowerAction::Stop | PowerAction::Reset);
        let entry = action.menu_item(guest, may(action), on_action.reform(move |_| action));
        groups[usize::from(may_lose_data)].push(entry);
    }
    groups
}

const MIGRATE_ICON: &str = "fa fa-fw fa-paper-plane-o";
const OPEN_GUEST_ICON: &str = "fa fa-fw fa-chevron-right";

/// Shared row actions builder for a Proxmox VE guest in tables and trees.
pub struct GuestRowActions<'a> {
    guest: ResourceView<'a>,
    power_privileges: u64,
    may_console: bool,
    migrate_blocked: Option<String>,
    on_power: Callback<PowerAction>,
    on_migrate: Callback<()>,
    on_console: Option<(Option<String>, Callback<bool>)>,
    on_open_guest: Option<(Option<String>, Callback<()>)>,
    on_open_pve_ui: Callback<()>,
    on_snapshots: Option<Callback<()>>,
}

impl<'a> GuestRowActions<'a> {
    pub fn new(
        guest: ResourceView<'a>,
        acl: &AclContext,
        remote: &str,
        vmid: u32,
        on_power: Callback<PowerAction>,
        on_migrate: Callback<()>,
        on_open_pve_ui: Callback<()>,
    ) -> Self {
        let may = |privs| check_guest_privs(acl, remote, vmid, privs);
        Self {
            power_privileges: [PRIV_RESOURCE_MANAGE, PRIV_RESOURCE_POWER_MANAGEMENT]
                .into_iter()
                .filter(|privilege| may(*privilege))
                .fold(0, |mask, privilege| mask | privilege),
            may_console: may(PRIV_SYS_CONSOLE),
            migrate_blocked: blocked_reason(
                (!may(PRIV_RESOURCE_MIGRATE)).then_some("Resource.Migrate"),
                None,
            ),
            guest,
            on_power,
            on_migrate,
            on_console: None,
            on_open_guest: None,
            on_open_pve_ui,
            on_snapshots: None,
        }
    }

    fn may_run(&self, action: PowerAction) -> bool {
        self.power_privileges & action.privilege() != 0
    }

    pub fn with_open_guest(
        mut self,
        open_blocked: Option<String>,
        on_open_guest: Callback<()>,
    ) -> Self {
        self.on_open_guest = Some((open_blocked, on_open_guest));
        self
    }

    pub fn with_console(
        mut self,
        pve_manager_version: Option<&Version>,
        on_console: Callback<bool>,
    ) -> Self {
        let blocked = utils::guest_console_unavailable_reason(
            &self.guest,
            self.may_console,
            pve_manager_version,
        );
        self.on_console = Some((blocked, on_console));
        self
    }

    pub fn with_snapshots(mut self, on_snapshots: Callback<()>) -> Self {
        self.on_snapshots = Some(on_snapshots);
        self
    }

    /// One power action by the status of the guest, Migrate, optional Open Guest, and a menu with
    /// the other actions.
    pub fn controls(&self) -> Html {
        let power = power_button_action(&self.guest).map(|action| {
            let on_activate = self.on_power.reform(move |_| action);
            action.icon(&self.guest, self.may_run(action), on_activate)
        });
        let open_guest = self.on_open_guest.as_ref().map(|(blocked, on_open)| {
            Tooltip::new(
                ActionIcon::new(OPEN_GUEST_ICON)
                    .aria_label(tr!("Open Guest"))
                    .disabled(blocked.is_some())
                    .on_activate(on_open.reform(|_| ())),
            )
            .tip(blocked.clone().unwrap_or_else(|| tr!("Open Guest")))
        });

        Row::new()
            .class(JustifyContent::FlexEnd)
            .with_optional_child(power)
            .with_child(action_tooltip(
                ActionIcon::new(MIGRATE_ICON)
                    .disabled(self.migrate_blocked.is_some())
                    .on_activate(self.on_migrate.reform(|_| ())),
                tr!("Migrate"),
                self.migrate_blocked.clone(),
            ))
            .with_optional_child(open_guest)
            .with_child(more_actions_button(self.menu(false)))
            .into()
    }

    /// The menu of actions for this guest (`row_controls = true` prepends the row icon actions for
    /// context menus).
    pub fn menu(&self, row_controls: bool) -> Menu {
        let row_entries = row_controls.then(|| {
            let power = power_button_action(&self.guest).map(|action| {
                let on_select = self.on_power.reform(move |_| action);
                action.menu_item(&self.guest, self.may_run(action), on_select)
            });
            let migrate = menu_entry(
                MenuItem::new(tr!("Migrate"))
                    .icon_class(MIGRATE_ICON)
                    .disabled(self.migrate_blocked.is_some())
                    .on_select(self.on_migrate.reform(|_| ())),
                self.migrate_blocked.clone(),
            );
            let open_guest = self.on_open_guest.as_ref().map(|(blocked, on_open)| {
                menu_entry(
                    MenuItem::new(tr!("Open Guest"))
                        .icon_class(OPEN_GUEST_ICON)
                        .disabled(blocked.is_some())
                        .on_select(on_open.reform(|_| ())),
                    blocked.clone(),
                )
            });
            power
                .into_iter()
                .chain([migrate])
                .chain(open_guest)
                .collect()
        });
        let [orderly, may_lose_data] =
            power_menu_entries(&self.guest, |action| self.may_run(action), &self.on_power);
        let console: Vec<MenuEntry> = self
            .on_console
            .as_ref()
            .map(|(blocked, on_console)| {
                console_menu_specs(&self.guest)
                    .into_iter()
                    .map(|(label, icon, novnc)| {
                        menu_entry(
                            MenuItem::new(label)
                                .icon_class(icon)
                                .disabled(blocked.is_some())
                                .on_select(on_console.reform(move |_| novnc)),
                            blocked.clone(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut extra = Vec::new();
        if let Some(on_snapshots) = &self.on_snapshots {
            extra.push(
                MenuItem::new(tr!("Snapshots"))
                    .icon_class("fa fa-fw fa-history")
                    .on_select(on_snapshots.reform(|_| ()))
                    .into(),
            );
        }
        extra.push(
            MenuItem::new(tr!("Open in PVE UI"))
                .icon_class("fa fa-fw fa-external-link")
                .on_select(self.on_open_pve_ui.reform(|_| ()))
                .into(),
        );
        grouped_menu([
            row_entries.unwrap_or_default(),
            orderly,
            may_lose_data,
            console,
            extra,
        ])
    }
}

/// The consoles of a guest in the row menus. The xterm.js console of a VM needs a serial port,
/// which the resource lists do not tell, so VMs only offer noVNC there.
fn console_menu_specs(guest: &ResourceView) -> Vec<(String, &'static str, bool)> {
    match guest {
        ResourceView::PveQemu(_) => vec![(tr!("Console (noVNC)"), "fa fa-fw fa-desktop", true)],
        ResourceView::PveLxc(_) => {
            vec![(tr!("Console (xterm.js)"), "fa fa-fw fa-terminal", false)]
        }
        _ => Vec::new(),
    }
}

/// A menu of the groups of entries that are not empty, with a separator between them.
fn grouped_menu(groups: impl IntoIterator<Item = Vec<MenuEntry>>) -> Menu {
    let mut menu = Menu::new();
    let groups = groups.into_iter().filter(|group| !group.is_empty());
    for (index, group) in groups.enumerate() {
        if index > 0 {
            menu.add_separator();
        }
        menu.add_items(group);
    }
    menu
}

/// The button at the end of a guest row with the menu of the actions that the row has no icon for.
pub fn more_actions_button(menu: Menu) -> MenuButton {
    let label = tr!("More Actions");
    MenuButton::new("")
        .class("pwt-button-text")
        .icon_class("fa fa-fw fa-ellipsis-v")
        .aria_label(label.clone())
        .tabindex(-1)
        .menu(menu)
        // a tooltip would cover the opened menu
        .attribute("title", label)
}

/// A dialog to confirm a power action on a guest. For a stop, it offers to abort active shutdown
/// tasks of the guest first, like Proxmox VE does, where the guest allows that.
#[derive(Clone, PartialEq, Properties)]
pub struct ConfirmGuestAction {
    action: PowerAction,
    /// The guest, labeled by name and VMID.
    guest: AttrValue,
    /// The remote of the guest, named in every question, as guest names and VMIDs repeat across
    /// remotes.
    remote: AttrValue,
    /// Whether to offer aborting active shutdown tasks of the guest before stopping it.
    #[prop_or(true)]
    can_overrule_shutdown: bool,
    /// Called with `(action, overrule_shutdown)` once the user confirms it.
    on_confirm: Callback<(PowerAction, bool)>,
    on_close: Callback<()>,
}

impl ConfirmGuestAction {
    pub fn new(
        action: PowerAction,
        guest: impl Into<AttrValue>,
        remote: impl Into<AttrValue>,
        on_confirm: impl Into<Callback<(PowerAction, bool)>>,
        on_close: impl Into<Callback<()>>,
    ) -> Self {
        yew::props!(Self {
            action,
            guest: guest.into(),
            remote: remote.into(),
            on_confirm: on_confirm.into(),
            on_close: on_close.into(),
        })
    }

    /// Whether a stop may first abort active shutdown tasks of the guest, see
    /// [`PowerAction::can_overrule_shutdown`].
    pub fn can_overrule_shutdown(mut self, can_overrule_shutdown: bool) -> Self {
        self.can_overrule_shutdown = can_overrule_shutdown;
        self
    }
}

impl From<ConfirmGuestAction> for VNode {
    fn from(val: ConfirmGuestAction) -> Self {
        VComp::new::<PdmConfirmGuestAction>(Rc::new(val), None).into()
    }
}

#[function_component(PdmConfirmGuestAction)]
fn confirm_guest_action(props: &ConfirmGuestAction) -> Html {
    // Unchecked by default; when enabled on an unmanaged guest, active shutdown tasks are aborted
    // before stopping.
    let overrule_shutdown = use_state(|| false);

    let guest = props.guest.as_str();
    let remote = props.remote.as_str();
    // full sentences per action so translators never see concatenated fragments
    let message = match props.action {
        PowerAction::Start => tr!(
            "Are you sure you want to start guest '{0}' on remote '{1}'?",
            guest,
            remote
        ),
        PowerAction::Shutdown => tr!(
            "Are you sure you want to shut down guest '{0}' on remote '{1}'?",
            guest,
            remote
        ),
        PowerAction::Stop => tr!(
            "Are you sure you want to stop guest '{0}' on remote '{1}' immediately? This is like pulling the power plug and may cause data loss.",
            guest,
            remote
        ),
        PowerAction::Reboot => tr!(
            "Are you sure you want to reboot guest '{0}' on remote '{1}'?",
            guest,
            remote
        ),
        PowerAction::Reset => tr!(
            "Are you sure you want to reset guest '{0}' on remote '{1}' immediately? This is like pressing the reset button of a computer and may cause data loss.",
            guest,
            remote
        ),
        PowerAction::Pause => tr!(
            "Are you sure you want to pause guest '{0}' on remote '{1}'?",
            guest,
            remote
        ),
        PowerAction::Hibernate => tr!(
            "Are you sure you want to hibernate guest '{0}' on remote '{1}'? Its memory is saved to disk, and starting it again resumes it.",
            guest,
            remote
        ),
        PowerAction::Resume => tr!(
            "Are you sure you want to resume guest '{0}' on remote '{1}'?",
            guest,
            remote
        ),
    };

    let is_stop = props.action == PowerAction::Stop;
    let content: Html = if is_stop && props.can_overrule_shutdown {
        Column::new()
            .gap(2)
            .with_child(message)
            .with_child(
                Checkbox::new()
                    .box_label(tr!("Overrule active shutdown tasks"))
                    .checked(*overrule_shutdown)
                    .on_change({
                        let overrule_shutdown = overrule_shutdown.clone();
                        move |checked| overrule_shutdown.set(checked)
                    }),
            )
            .into()
    } else {
        message.into()
    };

    let mut dialog = MessageBox::new(tr!("Confirm"), content).buttons(MessageBoxButtons::YesNo);
    if is_stop || props.action == PowerAction::Reset {
        // mark the actions that can lose data, like Proxmox VE does for a stop
        dialog = dialog.icon_class(classes!(
            "fa",
            "fa-exclamation-triangle",
            FontColor::Warning
        ));
    }
    dialog
        .on_close({
            let action = props.action;
            // not sent where the checkbox is hidden
            let overrule = is_stop && *overrule_shutdown && props.can_overrule_shutdown;
            let on_confirm = props.on_confirm.clone();
            let on_close = props.on_close.clone();
            move |confirm| {
                if confirm {
                    on_confirm.emit((action, overrule));
                }
                on_close.emit(());
            }
        })
        .into()
}

/// Returns whether the user has the privileges on the guest `vmid` of `remote`, where the guest
/// API calls check them.
pub fn check_guest_privs(acl: &AclContext, remote: &str, vmid: u32, privs: u64) -> bool {
    acl.check_privs(&["resource", remote, "guest", &vmid.to_string()], privs)
}

/// Returns why the configuration of a guest cannot be changed: a missing privilege, or else a
/// config lock, as Proxmox VE refuses changes to a locked guest.
pub fn config_change_blocked(
    acl: Option<&AclContext>,
    remote: &str,
    vmid: u32,
    lock: Option<&str>,
) -> Option<String> {
    let may_modify =
        acl.is_some_and(|acl| check_guest_privs(acl, remote, vmid, PRIV_RESOURCE_MODIFY));
    blocked_reason((!may_modify).then_some("Resource.Modify"), lock)
}

/// One-line hint shown above read-only configuration panels with the reason from
/// [`config_change_blocked`].
pub fn render_config_readonly_hint(reason: String) -> Row {
    Row::new()
        .gap(2)
        .class(AlignItems::Center)
        .with_child(Fa::new("info-circle"))
        .with_child(reason)
}

/// Converts a slice of static property names into the shared list expected by configuration panels.
pub fn editable_properties(names: &[&'static str]) -> Rc<Vec<AttrValue>> {
    Rc::new(names.iter().copied().map(AttrValue::Static).collect())
}

#[derive(PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuestType {
    Qemu,
    Lxc,
}

impl From<pdm_api_types::resource::GuestType> for GuestType {
    fn from(value: pdm_api_types::resource::GuestType) -> Self {
        match value {
            pdm_api_types::resource::GuestType::Qemu => GuestType::Qemu,
            pdm_api_types::resource::GuestType::Lxc => GuestType::Lxc,
        }
    }
}

impl Display for GuestType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuestType::Qemu => f.write_str("qemu"),
            GuestType::Lxc => f.write_str("lxc"),
        }
    }
}

impl From<GuestType> for ResourceType {
    fn from(value: GuestType) -> Self {
        match value {
            GuestType::Qemu => ResourceType::PveQemu,
            GuestType::Lxc => ResourceType::PveLxc,
        }
    }
}

impl From<GuestType> for Fa {
    fn from(val: GuestType) -> Self {
        let icon = match val {
            GuestType::Qemu => "desktop",
            GuestType::Lxc => "cubes",
        };
        Fa::new(icon)
    }
}

#[derive(PartialEq, Clone, Copy)]
pub struct GuestInfo {
    pub guest_type: GuestType,
    pub vmid: u32,
}

impl GuestInfo {
    fn new(guest_type: GuestType, vmid: u32) -> Self {
        Self { guest_type, vmid }
    }

    fn local_id(&self) -> String {
        match self.guest_type {
            GuestType::Qemu => format!("qemu/{}", self.vmid),
            GuestType::Lxc => format!("lxc/{}", self.vmid),
        }
    }

    /// Reads the configuration of the guest on `remote`, as the fields of its config type.
    pub async fn config(
        &self,
        remote: &str,
        state: pdm_api_types::ConfigurationState,
    ) -> Result<serde_json::Value, anyhow::Error> {
        let client = crate::pdm_client();
        let config = match self.guest_type {
            GuestType::Qemu => serde_json::to_value(
                client
                    .pve_qemu_config(remote, None, self.vmid, state, None)
                    .await?,
            )?,
            GuestType::Lxc => serde_json::to_value(
                client
                    .pve_lxc_config(remote, None, self.vmid, state, None)
                    .await?,
            )?,
        };
        Ok(config)
    }

    /// Changes settings of the guest on `remote`, given as the fields of its update type.
    pub async fn update_config(
        &self,
        remote: &str,
        update: serde_json::Value,
    ) -> Result<(), anyhow::Error> {
        let client = crate::pdm_client();
        match self.guest_type {
            GuestType::Qemu => {
                let update = serde_json::from_value(update)?;
                client
                    .pve_qemu_update_config(remote, None, self.vmid, &update)
                    .await?;
            }
            GuestType::Lxc => {
                let update = serde_json::from_value(update)?;
                client
                    .pve_lxc_update_config(remote, None, self.vmid, &update)
                    .await?;
            }
        }
        Ok(())
    }
}

pub enum Msg {
    SelectedView(tree::PveTreeNode),
    LoadFinished(
        Result<Vec<PveResource>, Error>,
        Result<RemoteUpdateSummary, Error>,
    ),
    UpdateAcl(AclContext),
}

#[derive(PartialEq)]
pub enum ViewState {
    /// Re-check the remote node TLS certificates (offered when the remote is unreachable).
    CertCheck,
}

pub struct PveRemoteComp {
    state: LoadableComponentState<ViewState>,
    view: tree::PveTreeNode,
    resources: Rc<Vec<PveResource>>,
    last_error: Option<String>,
    updates: LoadResult<RemoteUpdateSummary, Error>,
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
    _remote_list_handle: Option<ContextHandle<crate::RemoteList>>,
}

impl PveRemoteComp {
    /// Whether the remote is a cluster, from its nodes once the resources are loaded, otherwise
    /// from the remote list.
    fn is_cluster(&self, ctx: &LoadableComponentContext<Self>) -> bool {
        if self
            .resources
            .iter()
            .any(|resource| matches!(resource, PveResource::Node(_)))
        {
            tree::count_multiple_nodes(&self.resources)
        } else {
            remote_is_cluster(ctx.link(), &ctx.props().remote)
        }
    }

    fn get_pve_manager_version(&self, node: &str) -> Option<Version> {
        let updates = self.updates.data.as_ref()?;
        extract_package_version(updates, node, "pve-manager")
    }

    fn pve_manager_versions(&self) -> Rc<BTreeMap<String, Version>> {
        let versions = self
            .updates
            .data
            .as_ref()
            .map(|updates| {
                updates
                    .nodes
                    .keys()
                    .filter_map(|node| {
                        extract_package_version(updates, node, "pve-manager")
                            .map(|version| (node.clone(), version))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Rc::new(versions)
    }

    /// Look up the current record of the resource selected in the tree, which only passes the
    /// record from the time of selection; a migrated guest, for example, moves to another node.
    fn current_resource<'a>(&'a self, selected: &'a PveResource) -> &'a PveResource {
        let id = selected.as_resource_view().global_id();
        self.resources
            .iter()
            .find(|resource| resource.as_resource_view().global_id() == id)
            .unwrap_or(selected)
    }
}

pwt::impl_deref_mut_property!(PveRemoteComp, state, LoadableComponentState<ViewState>);

impl LoadableComponent for PveRemoteComp {
    type Message = Msg;
    type Properties = PveRemote;
    type ViewState = ViewState;

    fn create(ctx: &LoadableComponentContext<PveRemoteComp>) -> Self {
        ctx.link().repeated_load(5000);
        let _remote_list_handle = crate::watch_remotes(ctx.link());
        let (acl_context, _acl_context_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .expect("acl context not present");
        Self {
            state: LoadableComponentState::new(),
            view: PveTreeNode::Root,
            resources: Rc::new(Vec::new()),
            last_error: None,
            updates: LoadResult::new(),
            acl_context,
            _acl_context_handle,
            _remote_list_handle,
        }
    }

    fn update(&mut self, _ctx: &LoadableComponentContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::SelectedView(node) => {
                self.view = node;
            }
            Msg::LoadFinished(resources, updates) => {
                match resources {
                    Ok(res) => {
                        self.last_error = None;
                        self.resources = Rc::new(res);
                    }
                    Err(err) => self.last_error = Some(crate::error_text(&err)),
                };
                self.updates.update(updates);
            }
            Msg::UpdateAcl(acl_context) => self.acl_context = acl_context,
        }
        true
    }

    fn main_view(&self, ctx: &LoadableComponentContext<Self>) -> Html {
        let props = ctx.props();

        let remote = &props.remote;

        let cluster = self.is_cluster(ctx);

        let content: Html = match &self.view {
            PveTreeNode::Root => remote::PveRemotePanel::new(remote.clone())
                .cluster(cluster)
                .into(),
            PveTreeNode::Resource(selected) => match self.current_resource(selected) {
                PveResource::Node(node) => {
                    node::PveNodePanel::new(remote.clone(), node.node.clone(), node.clone())
                        .pve_manager_version(self.get_pve_manager_version(&node.node))
                        .into()
                }
                PveResource::Qemu(qemu) => {
                    qemu::QemuPanel::new(remote.clone(), qemu.node.clone(), qemu.clone())
                        .pve_manager_version(self.get_pve_manager_version(&qemu.node))
                        .into()
                }
                PveResource::Lxc(lxc) => {
                    lxc::LxcPanel::new(remote.clone(), lxc.node.clone(), lxc.clone())
                        .pve_manager_version(self.get_pve_manager_version(&lxc.node))
                        .into()
                }
                PveResource::Storage(storage) => storage::StoragePanel::new(
                    remote.clone(),
                    storage.node.clone(),
                    storage.clone(),
                )
                .into(),
                // the tree does not show the networks currently
                PveResource::Network(_) => Container::new().into(),
            },
        };
        let content = NavigationContainer::new().with_child(content);

        let link = ctx.link();

        let may_check_certificate = self.last_error.is_some()
            && self
                .acl_context
                .check_privs(&["resource", remote], PRIV_RESOURCE_AUDIT);

        let title: Html = Row::new()
            .gap(2)
            .class(AlignItems::Baseline)
            .with_child(Fa::new(remote_icon(RemoteType::Pve, cluster)))
            .with_child(
                Container::new()
                    .class("pdm-remote-title")
                    .with_child(
                        Container::from_tag("span")
                            .class("pwt-text-truncate")
                            .with_child(tr! {"Remote '{0}'", ctx.props().remote}),
                    )
                    .with_child(html! { <RemoteFolder remote={ctx.props().remote.clone()} /> }),
            )
            .into();

        let content =
            Container::new()
                .class("pwt-content-spacer")
                .class(FlexFit)
                .class("pwt-flex-direction-row")
                .with_child(
                    Panel::new()
                        // with the navigation, both panels fit into a window of 1280 px; capped
                        // like the datastore list of PBS remotes, so that wide windows widen the
                        // details
                        .min_width(400)
                        .max_width(900)
                        .style("flex", "1 1 0")
                        .class(FlexFit)
                        .border(true)
                        .title(title)
                        .header_class("pdm-remote-header")
                        .with_tool(
                            Button::new(tr!("Open Web UI"))
                                .icon_class("fa fa-external-link")
                                .on_activate({
                                    let link = ctx.link().clone();
                                    let remote = ctx.props().remote.clone();
                                    move |_| {
                                        if let Some(url) = get_deep_url(&link, &remote, None, "") {
                                            let _ = window().open_with_url(&url.href());
                                        }
                                    }
                                }),
                        )
                        .with_child(
                            Column::new()
                                .padding(4)
                                .class(FlexFit)
                                .gap(4)
                                .with_child(remote_overview::RemotePanel::new(
                                    remote.clone(),
                                    self.resources.clone(),
                                    self.last_error.clone(),
                                ))
                                // When the remote is unreachable this is often a rotated node
                                // certificate; offer the re-check right where the error shows.
                                // Without access to the remote, its loads fail for that, and
                                // the check would be refused as well.
                                .with_optional_child(may_check_certificate.then(|| {
                                    Row::new().with_child(
                                        Button::new(tr!("Check Certificate"))
                                            .icon_class("fa fa-certificate")
                                            .onclick(link.change_view_callback(|_| {
                                                Some(ViewState::CertCheck)
                                            })),
                                    )
                                }))
                                .with_child(html! {<hr/>})
                                .with_child(
                                    tree::PveTree::new(
                                        remote.to_string(),
                                        self.resources.clone(),
                                        self.loading(),
                                        link.callback(Msg::SelectedView),
                                        {
                                            let link = link.clone();
                                            move |_| link.send_reload()
                                        },
                                    )
                                    .pve_manager_versions(self.pve_manager_versions()),
                                ),
                        ),
                )
                .with_child(
                    Panel::new()
                        .class(FlexFit)
                        .border(true)
                        .min_width(400)
                        .with_child(content)
                        .style("flex", "1 1 0"),
                );
        NavigationContainer::new()
            .with_child(Panel::new().class(FlexFit).with_child(content))
            .into()
    }

    fn dialog_view(
        &self,
        ctx: &LoadableComponentContext<Self>,
        view_state: &Self::ViewState,
    ) -> Option<Html> {
        let link = ctx.link().clone();
        match view_state {
            ViewState::CertCheck => get_remote(&link, &ctx.props().remote).map(|remote| {
                RemoteCertCheck::new(remote)
                    .on_close(link.change_view_callback(|_| None))
                    .into()
            }),
        }
    }

    fn load(
        &self,
        ctx: &LoadableComponentContext<Self>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), anyhow::Error>>>> {
        let link = ctx.link().clone();
        let remote = ctx.props().remote.clone();
        Box::pin(async move {
            let client = crate::pdm_client();
            let (resources, updates) = futures::join!(
                client.pve_cluster_resources(&remote, None),
                client.pve_cluster_updates(&remote),
            );
            link.send_message(Msg::LoadFinished(resources, updates));
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use pdm_api_types::resource::{PveLxcResource, PveQemuResource};

    use super::*;

    fn qemu(status: &str, template: bool) -> PveResource {
        PveResource::Qemu(PveQemuResource {
            cpu: 0.0,
            maxcpu: 1.0,
            disk: 0,
            maxdisk: 0,
            ha_state: None,
            id: "remote/test/guest/100".into(),
            lock: None,
            maxmem: 0,
            mem: 0,
            name: "vm".into(),
            node: "node".into(),
            pool: String::new(),
            status: status.into(),
            tags: Vec::new(),
            template,
            uptime: 0,
            vmid: 100,
        })
    }

    fn lxc(status: &str) -> PveResource {
        PveResource::Lxc(PveLxcResource {
            cpu: 0.0,
            maxcpu: 1.0,
            disk: 0,
            maxdisk: 0,
            ha_state: None,
            id: "remote/test/guest/101".into(),
            lock: None,
            maxmem: 0,
            mem: 0,
            name: "ct".into(),
            node: "node".into(),
            pool: String::new(),
            status: status.into(),
            tags: Vec::new(),
            template: false,
            uptime: 0,
            vmid: 101,
        })
    }

    fn with_ha_state(mut guest: PveResource, state: &str) -> PveResource {
        match &mut guest {
            PveResource::Qemu(qemu) => qemu.ha_state = Some(state.into()),
            PveResource::Lxc(lxc) => lxc.ha_state = Some(state.into()),
            _ => unreachable!("not a guest"),
        }
        guest
    }

    fn possible_actions(guest: &PveResource) -> Vec<&'static str> {
        let guest = guest.as_resource_view();
        [
            (PowerAction::Start, "start"),
            (PowerAction::Shutdown, "shutdown"),
            (PowerAction::Stop, "stop"),
            (PowerAction::Reboot, "reboot"),
            (PowerAction::Reset, "reset"),
            (PowerAction::Pause, "pause"),
            (PowerAction::Hibernate, "hibernate"),
            (PowerAction::Resume, "resume"),
        ]
        .into_iter()
        .filter_map(|(action, name)| action.is_possible(&guest).then_some(name))
        .collect()
    }

    #[test]
    fn actions_by_state() {
        let running_qemu = ["shutdown", "stop", "reboot", "reset", "pause", "hibernate"];
        let cases = [
            (qemu("running", false), running_qemu.to_vec()),
            (qemu("stopped", false), vec!["start"]),
            (qemu("paused", false), vec!["stop", "reset", "resume"]),
            (qemu("prelaunch", false), vec!["stop", "reset", "resume"]),
            (qemu("suspended", false), vec!["stop", "reset", "resume"]),
            (qemu("guest-panicked", false), vec!["stop", "reset"]),
            (qemu("shutdown", false), vec!["start", "stop", "reset"]),
            (qemu("unknown", false), vec!["start", "stop", "reset"]),
            (qemu("running", true), vec![]),
            (lxc("running"), vec!["shutdown", "stop", "reboot"]),
            (lxc("stopped"), vec!["start"]),
            (lxc("unknown"), vec!["start", "stop"]),
        ];
        for (guest, expected) in cases {
            assert_eq!(possible_actions(&guest), expected, "{guest:?}");
        }
    }
    #[test]
    fn hibernate_needs_guest_without_ha() {
        let managed = with_ha_state(qemu("running", false), "started");
        assert_eq!(
            possible_actions(&managed),
            ["shutdown", "stop", "reboot", "reset", "pause"],
        );
        let ignored = with_ha_state(qemu("running", false), "ignored");
        assert!(possible_actions(&ignored).contains(&"hibernate"));
    }

    #[test]
    fn unavailable_reasons() {
        let reason = |action: PowerAction, guest: PveResource, may_manage: bool| {
            action.unavailable_reason(&guest.as_resource_view(), may_manage)
        };
        let running_ha = with_ha_state(qemu("running", false), "started");
        let cases = [
            (PowerAction::Shutdown, qemu("running", false), true, None),
            (PowerAction::Hibernate, qemu("running", false), true, None),
            (
                PowerAction::Shutdown,
                qemu("stopped", false),
                true,
                Some("Not possible in status 'Stopped'"),
            ),
            (
                PowerAction::Start,
                qemu("stopped", true),
                false,
                Some("Not possible for templates"),
            ),
            (
                PowerAction::Hibernate,
                lxc("running"),
                true,
                Some("Not possible for containers"),
            ),
            (
                PowerAction::Hibernate,
                running_ha,
                true,
                Some("Not possible for guests managed by HA"),
            ),
            (
                PowerAction::Start,
                lxc("stopped"),
                false,
                Some("Requires the Resource.PowerManagement privilege"),
            ),
        ];
        for (action, guest, may_manage, expected) in cases {
            let name = format!("{} {guest:?}", action.label());
            assert_eq!(
                reason(action, guest, may_manage).as_deref(),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn shutdown_menu_actions_apply_to_running_guests() {
        let guests = [
            (qemu("running", false), GuestType::Qemu),
            (lxc("running"), GuestType::Lxc),
        ];
        for (guest, guest_type) in guests {
            let guest = guest.as_resource_view();
            for action in shutdown_menu_actions(guest_type) {
                assert!(action.is_possible(&guest), "{}", action.label());
            }
        }
    }

    #[test]
    fn operator_can_stop_but_not_reset_or_resume_a_vm() {
        let operator =
            |action: PowerAction| pdm_api_types::ROLE_RESOURCE_OPERATOR & action.privilege() != 0;
        let vm = qemu("paused", false);
        let guest = vm.as_resource_view();
        assert_eq!(
            shutdown_button_action(&guest, operator),
            Some(PowerAction::Stop)
        );
        for action in [PowerAction::Reset, PowerAction::Resume] {
            assert!(action.is_possible(&guest));
            assert!(!action.is_enabled(&guest, operator(action)));
        }
    }

    #[test]
    fn shutdown_button_takes_a_menu_action_only_for_the_status() {
        let cases = [
            (qemu("running", false), true, Some(PowerAction::Shutdown)),
            (lxc("running"), true, Some(PowerAction::Shutdown)),
            (qemu("paused", false), true, Some(PowerAction::Stop)),
            (qemu("running", false), false, None),
            (qemu("stopped", false), true, None),
        ];
        let label = |action: Option<PowerAction>| action.map(|action| action.label());
        for (guest, may_manage, expected) in cases {
            let action = shutdown_button_action(&guest.as_resource_view(), |_| may_manage);
            assert_eq!(label(action), label(expected), "{guest:?}");
        }
    }

    #[test]
    fn power_button_by_status() {
        let cases = [
            (qemu("running", false), Some(PowerAction::Shutdown)),
            (qemu("stopped", false), Some(PowerAction::Start)),
            (qemu("paused", false), Some(PowerAction::Resume)),
            (qemu("suspended", false), Some(PowerAction::Resume)),
            (qemu("prelaunch", false), Some(PowerAction::Resume)),
            (qemu("unknown", false), Some(PowerAction::Start)),
            (qemu("io-error", false), Some(PowerAction::Stop)),
            (qemu("internal-error", false), Some(PowerAction::Stop)),
            (qemu("inmigrate", false), Some(PowerAction::Stop)),
            (qemu("running", true), None),
            (lxc("running"), Some(PowerAction::Shutdown)),
            (lxc("stopped"), Some(PowerAction::Start)),
            // HA does not change which primary power button fits the status
            (
                with_ha_state(qemu("stopped", false), "stopped"),
                Some(PowerAction::Start),
            ),
        ];
        let label = |action: Option<PowerAction>| action.map(|action| action.label());
        for (guest, expected) in cases {
            let action = power_button_action(&guest.as_resource_view());
            assert_eq!(label(action), label(expected), "{guest:?}");
        }
    }

    #[test]
    fn menu_power_actions_by_status() {
        let all_qemu = vec!["Reboot", "Pause", "Hibernate", "Stop", "Reset"];
        let cases = [
            (qemu("running", false), all_qemu.clone()),
            (qemu("paused", false), vec!["Stop", "Reset"]),
            (qemu("unknown", false), vec!["Stop", "Reset"]),
            (qemu("io-error", false), vec!["Reset"]),
            (qemu("stopped", false), vec![]),
            (qemu("running", true), vec![]),
            (lxc("running"), vec!["Reboot", "Stop"]),
            (lxc("stopped"), vec![]),
            // offered, but disabled with the reason
            (with_ha_state(qemu("running", false), "started"), all_qemu),
            // HA does not make an action apply that the status does not allow
            (with_ha_state(qemu("stopped", false), "stopped"), vec![]),
        ];
        for (guest, expected) in cases {
            let actions = menu_power_actions(&guest.as_resource_view());
            let labels: Vec<String> = actions.iter().map(PowerAction::label).collect();
            assert_eq!(labels, expected, "{guest:?}");
        }
    }

    #[test]
    fn disabled_menu_reasons_wrap_the_item_but_enabled_items_stay_in_the_menu() {
        let entry = |disabled| {
            menu_entry(
                MenuItem::new("action").disabled(disabled),
                [String::from("reason")],
            )
        };
        assert!(matches!(entry(true), MenuEntry::Component(_)));
        assert!(matches!(entry(false), MenuEntry::MenuItem(_)));
    }

    #[test]
    fn console_menu_entries_by_guest_type() {
        let vm = qemu("stopped", false);
        let vm_entries: Vec<_> = console_menu_specs(&vm.as_resource_view())
            .into_iter()
            .map(|(label, _, novnc)| (label, novnc))
            .collect();
        assert_eq!(vm_entries, vec![("Console (noVNC)".to_string(), true)]);

        let ct = lxc("running");
        let ct_entries: Vec<_> = console_menu_specs(&ct.as_resource_view())
            .into_iter()
            .map(|(label, _, novnc)| (label, novnc))
            .collect();
        assert_eq!(ct_entries, vec![("Console (xterm.js)".to_string(), false)]);

        let old: super::Version = "9.0.15".parse().unwrap();
        let supported: super::Version = "9.1.0".parse().unwrap();
        let reason = |g: &PveResource, may, ver| {
            super::utils::guest_console_unavailable_reason(&g.as_resource_view(), may, ver)
        };
        let vm_tpl = qemu("stopped", true);
        let mut ct_tpl = lxc("stopped");
        if let PveResource::Lxc(c) = &mut ct_tpl {
            c.template = true;
        }
        assert_eq!(
            reason(&vm_tpl, false, Some(&old)).as_deref(),
            Some("Not possible for templates")
        );
        assert_eq!(
            reason(&ct_tpl, true, Some(&supported)).as_deref(),
            Some("Not possible for templates")
        );
        assert_eq!(
            reason(&vm, false, Some(&supported)).as_deref(),
            Some("Requires the Sys.Console privilege")
        );
        assert_eq!(
            reason(&vm, true, Some(&old)).as_deref(),
            Some("The console requires Proxmox VE 9.1 or newer on node 'node'.")
        );
        assert_eq!(reason(&vm, true, Some(&supported)), None);
        assert_eq!(reason(&vm, true, None), None);
    }
}
