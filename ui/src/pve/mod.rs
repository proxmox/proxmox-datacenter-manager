use std::{fmt::Display, rc::Rc};

use gloo_utils::window;
use serde::{Deserialize, Serialize};
use yew::{
    prelude::Html,
    virtual_dom::{VComp, VNode},
};

use pwt::prelude::*;

use pwt::css::{AlignItems, FlexFit};
use pwt::props::{ContainerBuilder, WidgetBuilder};
use pwt::state::NavigationContainer;
use pwt::widget::{Button, Column, Container, Fa, Panel, Row};

use proxmox_yew_comp::{
    LoadableComponent, LoadableComponentContext, LoadableComponentMaster,
    LoadableComponentScopeExt, LoadableComponentState,
};

use proxmox_client::Error;

use pdm_api_types::{
    remote_updates::RemoteUpdateSummary,
    resource::{AsResourceView, PveResource, ResourceType},
};
use proxmox_deb_version::Version;

use crate::remotes::RemoteCertCheck;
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

/// A power action on a guest.
#[derive(PartialEq, Clone)]
pub enum Action {
    Start,
    Shutdown,
    Resume,
}

impl Action {
    /// The question to confirm this action for the guest labeled `guest` on `remote`.
    pub fn confirm_message(&self, guest: &str, remote: &str) -> String {
        // full sentences per action so translators never see concatenated fragments
        match self {
            Action::Start => tr!(
                "Are you sure you want to start guest '{0}' on remote '{1}'?",
                guest,
                remote
            ),
            Action::Shutdown => tr!(
                "Are you sure you want to shut down guest '{0}' on remote '{1}'?",
                guest,
                remote
            ),
            Action::Resume => tr!(
                "Are you sure you want to resume guest '{0}' on remote '{1}'?",
                guest,
                remote
            ),
        }
    }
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
        Self {
            state: LoadableComponentState::new(),
            view: PveTreeNode::Root,
            resources: Rc::new(Vec::new()),
            last_error: None,
            updates: LoadResult::new(),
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
                                .with_optional_child(self.last_error.is_some().then(|| {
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
