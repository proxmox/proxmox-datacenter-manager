use std::{fmt::Display, rc::Rc};

use anyhow::bail;
use gloo_utils::window;
use serde::{Deserialize, Serialize};
use yew::{
    html::IntoEventCallback,
    prelude::Html,
    virtual_dom::{VComp, VNode},
};

use pwt::prelude::*;

use pwt::css::{AlignItems, ColorScheme, FlexFit, FontColor};
use pwt::props::{ContainerBuilder, WidgetBuilder};
use pwt::state::NavigationContainer;
use pwt::widget::form::Checkbox;
use pwt::widget::{
    ActionIcon, Button, Column, Container, Fa, MessageBox, MessageBoxButtons, Panel, Row, Tooltip,
};

use proxmox_yew_comp::{
    AclContext, LoadableComponent, LoadableComponentContext, LoadableComponentMaster,
    LoadableComponentScopeExt, LoadableComponentState,
};

use proxmox_client::Error;

use pdm_api_types::{
    PRIV_RESOURCE_AUDIT, RemoteUpid,
    remote_updates::RemoteUpdateSummary,
    resource::{AsResourceView, PveResource, ResourceType, ResourceView},
};
pub use pdm_ui_shared::guest_actions::{PowerAction, is_ha_managed};
use proxmox_deb_version::Version;

use crate::remotes::RemoteCertCheck;
use crate::renderer::lines;
use crate::{LoadResult, extract_package_version, get_deep_url, get_remote};

pub mod lxc;
pub mod node;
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

/// Web interface helpers for [`PowerAction`].
pub trait PowerActionExt {
    fn label(&self) -> String;
    fn icon(
        &self,
        guest: &ResourceView,
        may_manage: bool,
        on_activate: impl IntoEventCallback<yew::Event>,
    ) -> Tooltip;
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
    fn label(&self) -> String {
        match self {
            PowerAction::Start => tr!("Start"),
            PowerAction::Shutdown => tr!("Shutdown"),
            PowerAction::Stop => tr!("Stop"),
            PowerAction::Resume => tr!("Resume"),
        }
    }

    /// An icon that triggers this action on the guest. It is disabled if the guest state does not
    /// allow the action or the user may not manage the guest, and its tooltip then names a
    /// missing privilege.
    fn icon(
        &self,
        guest: &ResourceView,
        may_manage: bool,
        on_activate: impl IntoEventCallback<yew::Event>,
    ) -> Tooltip {
        let (icon, scheme) = match self {
            PowerAction::Start => ("fa fa-fw fa-play", ColorScheme::Success),
            PowerAction::Shutdown => ("fa fa-fw fa-power-off", ColorScheme::Error),
            PowerAction::Stop => ("fa fa-fw fa-stop", ColorScheme::Error),
            PowerAction::Resume => ("fa fa-fw fa-play", ColorScheme::Warning),
        };
        let missing_privilege = (!may_manage).then_some("Resource.Manage");
        let blocked = blocked_reason(missing_privilege, None);
        let enabled = blocked.is_none() && self.is_possible(guest);
        action_tooltip(
            ActionIcon::new(icon)
                .disabled(!enabled)
                .class(enabled.then_some(scheme))
                .on_activate(on_activate),
            self.label(),
            blocked,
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
            // never offered, the API has no resume for containers
            (GuestType::Lxc, PowerAction::Resume) => bail!("cannot resume a container"),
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

/// Wraps an action icon with its label as accessible name and tooltip, adding the reason to the
/// tooltip if the action is blocked.
pub fn action_tooltip(icon: ActionIcon, label: String, blocked: Option<String>) -> Tooltip {
    let tooltip = Tooltip::new(icon.aria_label(label.clone()));
    match blocked {
        Some(reason) => tooltip.rich_tip(lines([label, reason])),
        None => tooltip.tip(label),
    }
}
/// A dialog to confirm a power action on a guest. For a stop, it offers to abort active shutdown
/// tasks of the guest first, unless HA manages the guest.
#[derive(Clone, PartialEq, Properties)]
pub struct ConfirmGuestAction {
    action: PowerAction,
    /// The guest, labeled by name and VMID.
    guest: AttrValue,
    /// The remote of the guest, named in every question, as guest names and VMIDs repeat across
    /// remotes.
    remote: AttrValue,
    #[prop_or_default]
    ha_managed: bool,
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

    /// Whether HA manages the guest, which rules out aborting its shutdown tasks.
    pub fn ha_managed(mut self, ha_managed: bool) -> Self {
        self.ha_managed = ha_managed;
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
        PowerAction::Resume => tr!(
            "Are you sure you want to resume guest '{0}' on remote '{1}'?",
            guest,
            remote
        ),
    };

    let is_stop = props.action == PowerAction::Stop;
    let content: Html = if is_stop && !props.ha_managed {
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
    if is_stop {
        // like Proxmox VE, mark the stop as the action that can lose data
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
            let overrule = is_stop && *overrule_shutdown && !props.ha_managed;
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
}

impl PveRemoteComp {
    fn get_pve_manager_version(&self, node: &str) -> Option<Version> {
        let updates = self.updates.data.as_ref()?;
        extract_package_version(updates, node, "pve-manager")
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

        let content: Html = match &self.view {
            PveTreeNode::Root => remote::PveRemotePanel::new(remote.clone()).into(),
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
            .class(AlignItems::Center)
            .with_child(Fa::new("server"))
            .with_child(tr! {"Remote '{0}'", ctx.props().remote})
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
                                .with_child(tree::PveTree::new(
                                    remote.to_string(),
                                    self.resources.clone(),
                                    self.loading(),
                                    link.callback(Msg::SelectedView),
                                    {
                                        let link = link.clone();
                                        move |_| link.send_reload()
                                    },
                                )),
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

    fn possible_actions(guest: &PveResource) -> Vec<&'static str> {
        let guest = guest.as_resource_view();
        [
            (PowerAction::Start, "start"),
            (PowerAction::Shutdown, "shutdown"),
            (PowerAction::Stop, "stop"),
            (PowerAction::Resume, "resume"),
        ]
        .into_iter()
        .filter_map(|(action, name)| action.is_possible(&guest).then_some(name))
        .collect()
    }

    #[test]
    fn actions_by_state() {
        let cases = [
            (qemu("running", false), vec!["shutdown", "stop"]),
            (qemu("stopped", false), vec!["start"]),
            (qemu("paused", false), vec!["stop", "resume"]),
            (qemu("prelaunch", false), vec!["stop", "resume"]),
            (qemu("guest-panicked", false), vec!["stop"]),
            (qemu("shutdown", false), vec!["start", "stop"]),
            (qemu("unknown", false), vec!["start", "stop"]),
            (qemu("running", true), vec![]),
            (lxc("running"), vec!["shutdown", "stop"]),
            (lxc("stopped"), vec!["start"]),
        ];
        for (guest, expected) in cases {
            assert_eq!(possible_actions(&guest), expected, "{guest:?}");
        }
    }
}
