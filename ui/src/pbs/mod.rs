use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;

use anyhow::Error;
use gloo_utils::window;
use yew::virtual_dom::{VComp, VNode};
use yew::{Html, Properties};

use proxmox_yew_comp::{
    AclContext, ConsoleType, LoadableComponent, LoadableComponentContext, LoadableComponentMaster,
    LoadableComponentScopeExt, LoadableComponentState, NodeState, StorageState, XTermJs,
};
use pwt::css::{AlignItems, FlexFit};
use pwt::prelude::*;
use pwt::state::NavigationContainer;
use pwt::tr;
use pwt::widget::{Button, Column, Container, Fa, Panel, Row, Tooltip, error_message};

mod tree;

mod datastore;
pub use datastore::DatastorePanel;

mod node;

mod snapshot_list;
pub use snapshot_list::SnapshotList;

use pbs_api_types::{DataStoreConfig, MaintenanceType};
use pdm_api_types::remotes::RemoteType;
use pdm_api_types::resource::{
    PbsDatastoreResource, PbsDatastoreStatus, PbsNodeResource, Resource, ResourceView,
};
use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_SYS_CONSOLE};

use crate::folders::RemoteFolder;
use crate::pbs::node::PbsNodePanel;
use crate::pbs::tree::PbsTree;
use crate::remotes::RemoteCertCheck;
use crate::renderer::remote_icon;
use crate::{get_deep_url, get_remote, pdm_client};

#[derive(Debug, Eq, PartialEq, Properties)]
pub struct PbsRemote {
    remote: String,
}

impl PbsRemote {
    pub fn new(remote: String) -> Self {
        Self { remote }
    }
}

impl From<PbsRemote> for VNode {
    fn from(val: PbsRemote) -> Self {
        VComp::new::<LoadableComponentMaster<PbsRemoteComp>>(Rc::new(val), None).into()
    }
}

/// The node name under which the shell of a Proxmox Backup Server is opened and checked.
const SHELL_NODE: &str = "localhost";

#[allow(clippy::large_enum_variant)]
pub enum Msg {
    SelectedView(tree::PbsTreeNode),
    ResourcesList(Result<Vec<DataStoreConfig>, Error>),
    DatastoreResources(Result<HashMap<String, PbsDatastoreResource>, Error>),
    UpdateAcl(AclContext),
}

#[derive(PartialEq)]
pub enum ViewState {
    /// Re-check the remote node TLS certificates (offered when the remote is unreachable).
    CertCheck,
}

#[doc(hidden)]
pub struct PbsRemoteComp {
    state: LoadableComponentState<ViewState>,
    datastores: Rc<Vec<DataStoreConfig>>,
    datastore_resources: Rc<HashMap<String, PbsDatastoreResource>>,
    view: tree::PbsTreeNode,
    last_error: Option<String>,
    status_error: Option<String>,
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
    _remote_list_handle: Option<ContextHandle<crate::RemoteList>>,
}

pwt::impl_deref_mut_property!(PbsRemoteComp, state, LoadableComponentState<ViewState>);

impl PbsRemoteComp {
    async fn load_datastores(remote: &str) -> Result<Vec<DataStoreConfig>, Error> {
        let datastores = pdm_client().pbs_list_datastores(remote).await?;
        Ok(datastores)
    }

    async fn load_datastore_resources(
        remote: &str,
    ) -> Result<HashMap<String, PbsDatastoreResource>, Error> {
        let resources = pdm_client().pbs_resources(remote, None).await?;
        Ok(resources
            .into_iter()
            .filter_map(|resource| match resource {
                Resource::PbsDatastore(datastore) => Some((datastore.name.clone(), datastore)),
                _ => None,
            })
            .collect())
    }
}

impl LoadableComponent for PbsRemoteComp {
    type Message = Msg;
    type Properties = PbsRemote;
    type ViewState = ViewState;

    fn create(ctx: &LoadableComponentContext<Self>) -> Self {
        // datastore configs rarely change, poll them as often as the PBS UI does
        ctx.link().repeated_load(15_000);
        let _remote_list_handle = crate::watch_remotes(ctx.link());
        let (acl_context, _acl_context_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .expect("acl context not present");
        Self {
            state: LoadableComponentState::new(),
            datastores: Rc::new(Vec::new()),
            datastore_resources: Rc::new(HashMap::new()),
            view: tree::PbsTreeNode::Root,
            last_error: None,
            status_error: None,
            acl_context,
            _acl_context_handle,
            _remote_list_handle,
        }
    }

    fn load(
        &self,
        _ctx: &LoadableComponentContext<Self>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), anyhow::Error>>>> {
        let link = _ctx.link().clone();
        let remote = _ctx.props().remote.clone();
        Box::pin(async move {
            // deliver each result on its own, so the configurations do not wait for the status
            futures::join!(
                async {
                    let datastores = Self::load_datastores(&remote).await;
                    link.send_message(Msg::ResourcesList(datastores));
                },
                async {
                    let resources = Self::load_datastore_resources(&remote).await;
                    link.send_message(Msg::DatastoreResources(resources));
                },
            );
            Ok(())
        })
    }

    fn update(&mut self, _ctx: &LoadableComponentContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::SelectedView(pbs_tree_node) => {
                self.view = pbs_tree_node;
            }
            Msg::ResourcesList(Ok(vec)) => {
                self.last_error = None;
                self.datastores = Rc::new(vec);
            }
            Msg::ResourcesList(Err(err)) => self.last_error = Some(crate::error_text(&err)),
            Msg::DatastoreResources(Ok(resources)) => {
                self.status_error = None;
                self.datastore_resources = Rc::new(resources);
            }
            Msg::DatastoreResources(Err(err)) => {
                self.status_error = Some(crate::error_text(&err));
                self.datastore_resources = Rc::new(HashMap::new());
            }
            Msg::UpdateAcl(acl_context) => self.acl_context = acl_context,
        }
        true
    }

    fn main_view(&self, ctx: &LoadableComponentContext<Self>) -> yew::Html {
        let props = ctx.props();

        let content: Html = match &self.view {
            tree::PbsTreeNode::Root => PbsNodePanel::new(props.remote.clone()).into(),
            tree::PbsTreeNode::Datastore(name) => {
                match self.datastores.iter().find(|config| config.name == *name) {
                    Some(config) => {
                        let status = self.datastore_resources.get(&config.name).cloned();
                        DatastorePanel::new(props.remote.clone(), config.clone(), status).into()
                    }
                    None => PbsNodePanel::new(props.remote.clone()).into(),
                }
            }
        };

        let content = NavigationContainer::new().with_child(content);

        let may_open_shell = self.acl_context.check_privs(
            &["resource", &props.remote, "node", SHELL_NODE],
            PRIV_SYS_CONSOLE,
        );
        let may_check_certificate = (self.last_error.is_some() || self.status_error.is_some())
            && self
                .acl_context
                .check_privs(&["resource", &props.remote], PRIV_RESOURCE_AUDIT);

        let title: Html = Row::new()
            .gap(2)
            .class(AlignItems::Baseline)
            .with_child(Fa::new(remote_icon(RemoteType::Pbs, false)))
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

        // one tool, so that both buttons stay together where the title leaves them no room
        let tools = Row::new()
            .gap(1)
            .with_child(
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
                Tooltip::new(
                    Button::new(tr!("Open Shell"))
                        .icon_class("fa fa-terminal")
                        .disabled(!may_open_shell)
                        .on_activate({
                            let remote = ctx.props().remote.clone();
                            move |_| {
                                XTermJs::open_xterm_js_viewer(
                                    ConsoleType::RemotePbsLoginShell(remote.clone()),
                                    SHELL_NODE,
                                    false,
                                )
                            }
                        }),
                )
                .tip((!may_open_shell).then(|| tr!("Requires the {0} privilege", "Sys.Console"))),
            );

        NavigationContainer::new()
            .with_child(
                Container::new()
                    .class("pwt-content-spacer")
                    .class("pwt-flex-direction-row")
                    .class(FlexFit)
                    .with_child(
                        Panel::new()
                            .border(true)
                            .class(FlexFit)
                            .title(title.clone())
                            .header_class("pdm-remote-header")
                            .style("flex", "1 1 0")
                            .max_width(500)
                            .with_tool(tools)
                            .with_child(
                                Column::new()
                                    .padding(4)
                                    .gap(4)
                                    .class(FlexFit)
                                    // an unreachable remote fails both loads with the same error
                                    .with_optional_child(
                                        self.last_error
                                            .as_deref()
                                            .or(self.status_error.as_deref())
                                            .map(error_message),
                                    )
                                    // A rotated node certificate often surfaces only as an
                                    // unreachable remote; offer the re-check where it shows.
                                    // Without access to the remote, its loads fail for that, and
                                    // the check would be refused as well.
                                    .with_optional_child(may_check_certificate.then(|| {
                                        Row::new().with_child(
                                            Button::new(tr!("Check Certificate"))
                                                .icon_class("fa fa-certificate")
                                                .onclick(ctx.link().change_view_callback(|_| {
                                                    Some(ViewState::CertCheck)
                                                })),
                                        )
                                    }))
                                    .with_child(PbsTree::new(
                                        props.remote.clone(),
                                        self.datastores.clone(),
                                        self.datastore_resources.clone(),
                                        self.loading(),
                                        ctx.link().callback(Msg::SelectedView),
                                        {
                                            let link = ctx.link().clone();
                                            move |_| link.send_reload()
                                        },
                                    )),
                            ),
                    )
                    .with_child(
                        Panel::new()
                            .style("flex", "2 1 0")
                            .border(true)
                            .class(FlexFit)
                            .with_child(content),
                    ),
            )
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
}

/// Renders the icon of a Proxmox Backup Server node with its status.
pub fn render_node_status_icon(node: &PbsNodeResource) -> Container {
    let state = match ResourceView::PbsNode(node).status() {
        "online" => NodeState::Online,
        _ => NodeState::Offline,
    };
    Container::new()
        .class("pdm-type-icon")
        .with_child(Fa::new("building-o").fixed_width())
        .with_child(Fa::from(state).fixed_width().class("status-icon"))
}

/// Renders the given datastore icon with the status of the datastore, if it is known.
pub fn render_datastore_status_icon(icon: &str, status: Option<PbsDatastoreStatus>) -> Container {
    let status = match status {
        Some(PbsDatastoreStatus::Online) => StorageState::Available.into(),
        Some(PbsDatastoreStatus::UnderMaintenance) => Fa::new("wrench"),
        Some(PbsDatastoreStatus::NotMounted) => Fa::new("plug"),
        Some(PbsDatastoreStatus::Error) => StorageState::Unavailable.into(),
        None => StorageState::Unknown.into(),
    };
    Container::new()
        .class("pdm-type-icon")
        .with_child(Fa::new(icon).fixed_width())
        .with_child(status.fixed_width().class("status-icon"))
}

/// Return a translated string for a maintenance mode type.
pub fn maintenance_type_text(maintenance_type: MaintenanceType) -> String {
    match maintenance_type {
        MaintenanceType::ReadOnly => tr!("Read-only"),
        MaintenanceType::Offline => tr!("Offline"),
        MaintenanceType::Delete => tr!("Deleting"),
        MaintenanceType::Unmount => tr!("Unmounting"),
        MaintenanceType::S3Refresh => tr!("S3 refresh"),
        MaintenanceType::UnknownEnumValue(mode_type) => {
            tr!("Unknown Mode '{0}'", mode_type)
        }
    }
}
