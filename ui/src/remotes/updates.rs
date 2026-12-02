use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Deref;
use std::pin::Pin;
use std::rc::Rc;

use futures::Future;
use yew::virtual_dom::{Key, VComp, VNode};
use yew::{ContextHandle, Html, Properties, html};

use pdm_api_types::remote_updates::{
    NodeUpdateStatus, NodeUpdateSummary, ProductRepositoryStatus, RemoteUpdateStatus,
    RemoteUpdateSummary, UpdateSummary,
};
use pdm_api_types::remotes::RemoteType;
use pdm_api_types::{PRIV_RESOURCE_MODIFY, PRIV_SYS_CONSOLE};
use pwt::css::{AlignItems, FlexFit, TextAlign};
use pwt::widget::data_table::{DataTableCellRenderArgs, DataTableCellRenderer};

use proxmox_yew_comp::utils::render_epoch;
use proxmox_yew_comp::{
    AclContext, AptHistory, AptPackageManager, AptRepositories, ConsoleType, ExistingProduct,
    LoadableComponent, LoadableComponentContext, LoadableComponentMaster,
    LoadableComponentScopeExt, LoadableComponentState, XTermJs,
};
use pwt::props::{CssBorderBuilder, CssPaddingBuilder, WidgetStyleBuilder};
use pwt::widget::{Button, Container, Panel, Progress, TabBarItem, TabPanel, Tooltip};
use pwt::{
    css,
    css::FontColor,
    props::{ContainerBuilder, ExtractPrimaryKey, StorageLocation, WidgetBuilder},
    state::{Selection, SlabTree, TreeStore},
    tr,
    widget::{
        Column, Fa, Row,
        data_table::{DataTable, DataTableColumn, DataTableHeader},
    },
};

use super::PackageVersions;
use crate::renderer::{lines, remote_icon};
use crate::{
    check_pdm_subscription, compare_package_versions, get_deep_url, get_deep_url_low_level,
    pdm_client, pdm_subscription_alert,
};

/// Returns the list of the available updates of a node, or which privilege it needs if the user
/// lacks it, instead of a permission error from loading it.
pub(crate) fn render_update_list(
    acl: &AclContext,
    remote: &str,
    node: &str,
    list: impl FnOnce() -> Html,
) -> Html {
    if acl.check_privs(
        &["resource", remote, "node", node, "system"],
        PRIV_RESOURCE_MODIFY,
    ) {
        return list();
    }
    Container::new()
        .padding(4)
        .with_child(tr!(
            "Listing and refreshing the available updates requires the {0} privilege.",
            "Resource.Modify"
        ))
        .into()
}

#[derive(PartialEq, Properties)]
pub struct UpdateTree {}

impl UpdateTree {
    pub fn new() -> Self {
        yew::props!(Self {})
    }
}

impl From<UpdateTree> for VNode {
    fn from(value: UpdateTree) -> Self {
        let comp = VComp::new::<LoadableComponentMaster<UpdateTreeComponent>>(Rc::new(value), None);
        VNode::from(comp)
    }
}

#[derive(Clone, PartialEq, Debug, PartialOrd, Default)]
pub(super) enum MixedVersions {
    #[default]
    None,
    DifferentMajor,
    DifferentMinor,
    DifferentPatch,
}

#[derive(Default)]
pub(super) struct ProductVersionSummary {
    pub highest: Option<String>,
    pub oldest: Option<String>,
    pub mixed: MixedVersions,
    pub counts: Vec<(String, u32)>,
}

pub(crate) fn highest_product_version<'a>(
    versions: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    versions
        .into_iter()
        .max_by(|a, b| compare_package_versions(a, b))
}

pub(super) fn summarize_product_versions<'a>(
    versions: impl IntoIterator<Item = &'a str>,
) -> ProductVersionSummary {
    let mut versions: Vec<&str> = versions.into_iter().collect();
    if versions.is_empty() {
        return ProductVersionSummary::default();
    }
    versions.sort_by(|a, b| compare_package_versions(a, b));

    let highest = versions.last().map(|v| (*v).to_string());
    let mut oldest = None;
    let mut mixed = MixedVersions::None;
    if versions.len() > 1 {
        let lowest_version = versions.first().unwrap();
        let highest_version = versions.last().unwrap();
        if lowest_version != highest_version {
            oldest = Some((*lowest_version).to_string());
        }

        let mut lowest = lowest_version.split('.');
        let mut highest_parts = highest_version.split('.');
        if lowest.next().unwrap_or("~") != highest_parts.next().unwrap_or("~") {
            mixed = MixedVersions::DifferentMajor;
        } else if lowest.next().unwrap_or("~") != highest_parts.next().unwrap_or("~") {
            mixed = MixedVersions::DifferentMinor;
        } else if lowest.next().unwrap_or("~") != highest_parts.next().unwrap_or("~") {
            mixed = MixedVersions::DifferentPatch;
        }
    }

    let mut counts: Vec<(String, u32)> = Vec::new();
    for version in versions.into_iter().rev() {
        match counts.last_mut() {
            Some((last, count)) if last == version => *count += 1,
            _ => counts.push((version.to_string(), 1)),
        }
    }

    ProductVersionSummary {
        highest,
        oldest,
        mixed,
        counts,
    }
}

#[derive(Clone, PartialEq, Debug)]
struct RemoteEntry {
    remote: String,
    ty: RemoteType,
    product_version: Option<String>,
    mixed_versions: MixedVersions,
    /// The oldest product version, if the nodes do not all run the same.
    oldest_version: Option<String>,
    /// How many nodes run each product version, newest first.
    version_counts: Vec<(String, u32)>,
    number_of_failed_nodes: u32,
    number_of_nodes: u32,
    node_names: Vec<String>,
    number_of_updatable_nodes: u32,
    repo_status: ProductRepositoryStatus,
    poll_status: RemoteUpdateStatus,
    poll_message: Option<String>,
}

#[derive(Clone, PartialEq, Debug)]
struct NodeEntry {
    remote: String,
    node: String,
    ty: RemoteType,
    summary: NodeUpdateSummary,
    flat: bool,
}

/// The icon of a node, which is that of its remote if the node is shown in its place.
fn node_icon(entry: &NodeEntry) -> &'static str {
    match entry.ty {
        _ if entry.flat => remote_icon(entry.ty, false),
        RemoteType::Pve => "building",
        RemoteType::Pbs => "building-o",
    }
}

#[derive(Clone, PartialEq, Debug)]
enum UpdateTreeEntry {
    Root,
    Remote(RemoteEntry),
    Node(NodeEntry),
}

impl UpdateTreeEntry {
    fn name(&self) -> &str {
        match &self {
            Self::Root => "",
            Self::Remote(data) => &data.remote,
            Self::Node(data) => {
                if data.flat {
                    &data.remote
                } else {
                    &data.node
                }
            }
        }
    }
}

impl ExtractPrimaryKey for UpdateTreeEntry {
    fn extract_key(&self) -> yew::virtual_dom::Key {
        Key::from(match self {
            UpdateTreeEntry::Root => "/".to_string(),
            UpdateTreeEntry::Remote(data) => format!("/{}", data.remote),
            UpdateTreeEntry::Node(data) => format!("/{}/{}", data.remote, data.node),
        })
    }
}

enum RemoteUpdateTreeMsg {
    LoadFinished(UpdateSummary),
    KeySelected(Option<Key>),
    RefreshAll,
    RefreshFinished,
    CheckSubscription,
    UpdateAcl(AclContext),
}

struct UpdateTreeComponent {
    state: LoadableComponentState<ViewState>,
    store: TreeStore<UpdateTreeEntry>,
    // kept across renders, so that the tree keeps the column widths and the hidden columns
    columns: Rc<Vec<DataTableHeader<UpdateTreeEntry>>>,
    selection: Selection,
    selected_key: Option<Key>,
    refreshing: bool,
    /// The folder page that shows the tree, which limits it to the folder's subtree.
    folder: Option<String>,
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
    _remote_list_handle: Option<ContextHandle<crate::RemoteList>>,
}

pwt::impl_deref_mut_property!(
    UpdateTreeComponent,
    state,
    LoadableComponentState<ViewState>
);

fn lookup_selected_entry(
    store: &TreeStore<UpdateTreeEntry>,
    key: Option<&Key>,
) -> Option<UpdateTreeEntry> {
    key.and_then(|key| {
        store
            .read()
            .lookup_node(key)
            .map(|node| node.record().clone())
    })
}

fn default_sorter(a: &UpdateTreeEntry, b: &UpdateTreeEntry) -> Ordering {
    a.name().cmp(b.name())
}

impl UpdateTreeComponent {
    fn columns(store: TreeStore<UpdateTreeEntry>) -> Rc<Vec<DataTableHeader<UpdateTreeEntry>>> {
        Rc::new(vec![
            DataTableColumn::new(tr!("Name"))
                .tree_column(store)
                .flex(2)
                .render(|entry: &UpdateTreeEntry| {
                    let icon = match entry {
                        UpdateTreeEntry::Remote(remote_entry) => {
                            Some(remote_icon(remote_entry.ty, true))
                        }
                        UpdateTreeEntry::Node(node_entry) => Some(node_icon(node_entry)),
                        _ => None,
                    };

                    Row::new()
                        .class(css::AlignItems::Baseline)
                        .gap(2)
                        .with_optional_child(icon.map(Fa::new))
                        .with_child(entry.name())
                        .into()
                })
                .sorter(default_sorter)
                .into(),
            DataTableColumn::new(tr!("Version"))
                .flex(1)
                .render_cell(DataTableCellRenderer::new(
                    move |args: &mut DataTableCellRenderArgs<UpdateTreeEntry>| {
                        render_version_column(args.record(), args.is_expanded())
                    },
                ))
                .into(),
            DataTableColumn::new(tr!("Update Status"))
                .flex(1)
                .render_cell(DataTableCellRenderer::new(
                    move |args: &mut DataTableCellRenderArgs<UpdateTreeEntry>| {
                        render_update_status_column(args.record(), args.is_expanded())
                    },
                ))
                .into(),
            DataTableColumn::new(tr!("Repository Status"))
                .flex(1)
                .render_cell(DataTableCellRenderer::new(
                    move |args: &mut DataTableCellRenderArgs<UpdateTreeEntry>| {
                        render_repo_status_column(args.record(), args.is_expanded())
                    },
                ))
                .into(),
        ])
    }
}

fn build_store_from_response(update_summary: UpdateSummary) -> SlabTree<UpdateTreeEntry> {
    let mut tree = SlabTree::new();

    let mut root = tree.set_root(UpdateTreeEntry::Root);
    root.set_expanded(true);

    for (remote_name, remote_summary) in update_summary.remotes.deref() {
        if remote_summary.nodes.len() == 1 {
            if let Some((node_name, node_summary)) = remote_summary.nodes.iter().take(1).next() {
                root.append(UpdateTreeEntry::Node(NodeEntry {
                    remote: remote_name.clone(),
                    node: node_name.clone(),
                    ty: remote_summary.remote_type,
                    summary: node_summary.clone(),
                    flat: true,
                }));

                continue;
            }
        }

        let mut remote_entry = root.append(UpdateTreeEntry::Remote(RemoteEntry {
            remote: remote_name.clone(),
            ty: remote_summary.remote_type,
            product_version: None,
            mixed_versions: MixedVersions::None,
            oldest_version: None,
            version_counts: Vec::new(),
            number_of_nodes: 0,
            node_names: remote_summary.nodes.keys().cloned().collect(),
            number_of_updatable_nodes: 0,
            number_of_failed_nodes: 0,
            repo_status: ProductRepositoryStatus::Ok,
            poll_status: remote_summary.status.clone(),
            poll_message: remote_summary.status_message.clone(),
        }));
        remote_entry.set_expanded(false);

        let mut product_versions: Vec<String> = vec![];
        let number_of_nodes = remote_summary.nodes.len();
        let mut number_of_updatable_nodes = 0;
        let mut number_of_failed_nodes = 0;
        let mut repo_status = ProductRepositoryStatus::Ok;

        // use a BTreeMap to get a stable order. Can be removed once there is proper version
        // comparison in place.
        let nodes = BTreeMap::from_iter(remote_summary.nodes.deref());

        for (node_name, node_summary) in nodes {
            match classify_node_update(node_summary) {
                NodeUpdateState::Updatable => number_of_updatable_nodes += 1,
                NodeUpdateState::Failed => number_of_failed_nodes += 1,
                NodeUpdateState::UpToDate => {}
            }

            // A failed node carries no meaningful repository status, so only successfully polled
            // nodes contribute to the aggregate.
            if node_summary.status == NodeUpdateStatus::Success
                && node_summary.repository_status > repo_status
            {
                repo_status = node_summary.repository_status;
            }
            let entry = NodeEntry {
                remote: remote_name.clone(),
                node: node_name.clone(),
                ty: remote_summary.remote_type,
                summary: node_summary.clone(),
                flat: false,
            };

            if let Some(version) = entry.summary.product_version(entry.ty) {
                product_versions.push(version.to_string());
            }

            remote_entry.append(UpdateTreeEntry::Node(entry));
        }

        let versions = summarize_product_versions(product_versions.iter().map(String::as_str));

        if let UpdateTreeEntry::Remote(info) = remote_entry.record_mut() {
            info.number_of_updatable_nodes = number_of_updatable_nodes;
            info.number_of_nodes = number_of_nodes as u32;
            info.number_of_failed_nodes = number_of_failed_nodes as u32;
            info.product_version = versions.highest;
            info.mixed_versions = versions.mixed;
            info.oldest_version = versions.oldest;
            info.version_counts = versions.counts;
            info.repo_status = repo_status;
        }
    }

    tree
}

#[derive(PartialEq)]
enum ViewState {
    ShowSubscriptionAlert,
}

impl LoadableComponent for UpdateTreeComponent {
    type Properties = UpdateTree;
    type Message = RemoteUpdateTreeMsg;
    type ViewState = ViewState;

    fn create(ctx: &LoadableComponentContext<Self>) -> Self {
        let link = ctx.link();

        let store = TreeStore::new().view_root(false);
        store.set_sorter(default_sorter);

        link.repeated_load(5000);

        let selection = Selection::new().on_select(link.callback(|selection: Selection| {
            RemoteUpdateTreeMsg::KeySelected(selection.selected_key())
        }));

        let (acl_context, _acl_context_handle) = link
            .context(link.callback(RemoteUpdateTreeMsg::UpdateAcl))
            .expect("acl context not present");
        // decides with the privileges whether "Refresh all" is possible
        let _remote_list_handle = crate::watch_remotes(link);

        Self {
            state: LoadableComponentState::new(),
            columns: Self::columns(store.clone()),
            store: store.clone(),
            selection,
            selected_key: None,
            refreshing: false,
            folder: crate::folders::FolderScope::of(link),
            acl_context,
            _acl_context_handle,
            _remote_list_handle,
        }
    }

    fn load(
        &self,
        ctx: &LoadableComponentContext<Self>,
    ) -> Pin<Box<dyn Future<Output = Result<(), anyhow::Error>>>> {
        let link = ctx.link().clone();

        let folder = self.folder.clone();
        Box::pin(async move {
            let updates = pdm_client()
                .remote_update_summary(None, folder.as_deref())
                .await
                .map_err(crate::shown_error)?;
            link.send_message(Self::Message::LoadFinished(updates));

            Ok(())
        })
    }

    fn dialog_view(
        &self,
        ctx: &LoadableComponentContext<Self>,
        view_state: &Self::ViewState,
    ) -> Option<Html> {
        let link = ctx.link().clone();
        match view_state {
            ViewState::ShowSubscriptionAlert => Some(
                pdm_subscription_alert(move |_| {
                    link.change_view(None);
                    link.send_message(RemoteUpdateTreeMsg::RefreshAll);
                })
                .into(),
            ),
        }
    }

    fn update(&mut self, ctx: &LoadableComponentContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Self::Message::LoadFinished(updates) => {
                let data = build_store_from_response(updates);
                self.store.write().update_root_tree(data);
                self.store.set_sorter(default_sorter);

                return true;
            }
            Self::Message::RefreshFinished => {
                self.refreshing = false;
                return true;
            }
            Self::Message::KeySelected(key) => {
                self.selected_key = key;
                return true;
            }
            Self::Message::UpdateAcl(acl_context) => {
                self.acl_context = acl_context;
                return true;
            }
            Self::Message::CheckSubscription => {
                let link = ctx.link().clone();

                self.refreshing = true;
                link.clone().spawn(async move {
                    // Use the PDM subscription check for the global refresh all.
                    let is_active = check_pdm_subscription().await;
                    if !is_active {
                        link.change_view(Some(ViewState::ShowSubscriptionAlert));
                        link.send_message(RemoteUpdateTreeMsg::RefreshFinished);
                    } else {
                        link.send_message(RemoteUpdateTreeMsg::RefreshAll);
                    }
                });
            }
            Self::Message::RefreshAll => {
                let link = ctx.link().clone();

                // until the refresh task started, so that it is not started twice
                self.refreshing = true;
                link.clone().spawn(async move {
                    let client = pdm_client();

                    match client.refresh_remote_update_summary().await {
                        Ok(upid) => {
                            link.show_task_progress(upid.to_string());
                        }
                        Err(err) => {
                            link.show_error(
                                tr!("Could not refresh update status."),
                                crate::error_text(&err),
                                false,
                            );
                        }
                    }
                    link.send_message(RemoteUpdateTreeMsg::RefreshFinished);
                });
            }
        }

        // both refresh messages change the refresh state, which the panel shows
        true
    }

    fn main_view(&self, ctx: &LoadableComponentContext<Self>) -> yew::Html {
        Container::new()
            .class("pwt-content-spacer")
            .class(FlexFit)
            .class("pwt-flex-direction-row")
            .with_child(self.render_update_tree_panel(ctx))
            .with_child(self.render_update_list_panel(ctx))
            .into()
    }
}

impl UpdateTreeComponent {
    fn render_update_tree_panel(&self, ctx: &LoadableComponentContext<Self>) -> Panel {
        let table = DataTable::new(self.columns.clone(), self.store.clone())
            .selection(self.selection.clone())
            .striped(false)
            .borderless(true)
            .show_header(true)
            .class(css::FlexFit);

        // the summary needs only Resource.Audit, querying the remotes again Resource.Modify
        let may_refresh = crate::may_refresh_remotes(ctx.link(), &self.acl_context, None);
        let refresh_all_button = Button::new(tr!("Refresh all"))
            .disabled(self.refreshing || !may_refresh)
            .on_activate({
                let link = ctx.link().clone();
                move |_| {
                    link.send_message(RemoteUpdateTreeMsg::CheckSubscription);
                }
            });

        let title: Html = Row::new()
            .gap(2)
            .class(AlignItems::Baseline)
            .with_child(Fa::new("refresh"))
            .with_child(tr!("Remote System Updates"))
            .into();

        let mut panel = Panel::new().title(title);
        if self.folder.is_none() {
            panel.add_tool(Tooltip::new(refresh_all_button).tip(if may_refresh {
                tr!(
                    "Reload the pending updates that the nodes of all remotes you may modify last found. Refreshing a node checks it for new updates."
                )
            } else {
                tr!("Requires the {0} privilege on a remote", "Resource.Modify")
            }));
        }
        panel
            // with the navigation, both panels fit into a window of 1280 px
            .min_width(400)
            .style("flex", "1 1 0")
            .class(FlexFit)
            .border(true)
            .with_optional_child(
                self.refreshing.then_some(
                    Container::new().style("position", "relative").with_child(
                        Progress::new()
                            .style("position", "absolute")
                            .style("left", "0")
                            .style("right", "0"),
                    ),
                ),
            )
            .with_child(table)
    }

    fn render_node_panel(&self, ctx: &LoadableComponentContext<Self>, entry: &NodeEntry) -> Html {
        let NodeEntry {
            remote,
            node,
            ty,
            summary,
            ..
        } = entry;

        let title: Html = Row::new()
            .gap(2)
            .class(AlignItems::Baseline)
            .with_child(Fa::new(node_icon(entry)))
            .with_child(match ty {
                // TRANSLATORS: The first parameter is the name of the remote, the second one the
                // name of the node.
                RemoteType::Pve => tr!("{1} on {0}", remote, node),
                // the only node of a PBS remote is always called localhost
                RemoteType::Pbs => remote.clone(),
            })
            .into();
        let base_url = format!("/{ty}/remotes/{remote}/nodes/{node}/apt");

        let updates: Html = if summary.status == NodeUpdateStatus::Success {
            let subscription_url = format!("/{ty}/remotes/{remote}/nodes/{node}/subscription");
            let task_base_url = format!("/{ty}/remotes/{remote}/tasks");

            let apt = AptPackageManager::new()
                .base_url(base_url.clone())
                .task_base_url(task_base_url)
                .enable_upgrade(true)
                .show_update_changelogs(true)
                .subscription_url(subscription_url.clone())
                .on_upgrade({
                    let link = ctx.link().clone();
                    let remote = remote.clone();
                    let node = node.clone();
                    let ty = *ty;

                    move |_| match ty {
                        RemoteType::Pve => {
                            let id = format!("node/{node}::apt");
                            if let Some(url) = get_deep_url(&link, &remote, None, &id) {
                                let _ = gloo_utils::window().open_with_url(&url.href());
                            }
                        }
                        RemoteType::Pbs => {
                            let hash = "#pbsServerAdministration:updates";
                            if let Some(url) = get_deep_url_low_level(&link, &remote, None, hash) {
                                let _ = gloo_utils::window().open_with_url(&url.href());
                            }
                        }
                    }
                });

            let product = match ty {
                RemoteType::Pve => ExistingProduct::PVE,
                RemoteType::Pbs => ExistingProduct::PBS,
            };

            let repo_status = Container::new().min_height(150).with_child(
                AptRepositories::new()
                    .product(product)
                    .status_only(true)
                    .subscription_url(subscription_url)
                    .base_url(base_url.clone()),
            );

            let packages = render_update_list(&self.acl_context, remote, node, || apt.into());

            // Loading the package list advances last_refresh itself. Only recreate the widgets
            // when the node or its reported update count or repository status changes.
            Column::new()
                .key(format!(
                    "{base_url}/{}/{:?}",
                    summary.number_of_updates, summary.repository_status
                ))
                .class(FlexFit)
                .with_child(repo_status)
                .with_child(html! {<div role="separator" class="pwt-w-100 pwt-horizontal-rule"/>})
                .with_child(packages)
                .into()
        } else {
            pwt::widget::error_message(&tr!(
                "Could not fetch update status: {0}",
                summary.status_message.as_deref().unwrap_or_default()
            ))
            .into()
        };

        let versions = PackageVersions::new(remote.clone(), *ty).node(node.clone());

        // A login shell through PDM, for upgrading by hand when the web UI of the remote, which
        // the Upgrade button opens, cannot be reached from the browser.
        let may_console = self
            .acl_context
            .check_privs(&["resource", remote, "node", node], PRIV_SYS_CONSOLE);
        let shell_supported = shell_supported(entry);
        let shell_tip = if !may_console {
            Some(tr!("Requires the {0} privilege", "Sys.Console"))
        } else if !shell_supported {
            Some(tr!("Requires pve-manager 9.1.0 or newer"))
        } else {
            None
        };
        let shell_button = Button::new(tr!("Open Shell"))
            .icon_class("fa fa-terminal")
            .disabled(!may_console || !shell_supported)
            .on_activate({
                let console_type = match ty {
                    RemoteType::Pve => ConsoleType::RemotePveLoginShell(remote.clone()),
                    RemoteType::Pbs => ConsoleType::RemotePbsLoginShell(remote.clone()),
                };
                let node = node.clone();
                move |_| XTermJs::open_xterm_js_viewer(console_type.clone(), &node, false)
            });
        let shell_button: Html = match shell_tip {
            Some(tip) => Tooltip::new(shell_button).tip(tip).into(),
            None => shell_button.into(),
        };

        TabPanel::new()
            .class(FlexFit)
            .border(true)
            .min_width(400)
            .style("flex", "1 1 0")
            .title(title)
            .tool(shell_button)
            .state_id(StorageLocation::session("RemoteUpdatesNodeState"))
            .with_item(
                TabBarItem::new()
                    .key("updates")
                    .label(tr!("Updates"))
                    .icon_class("fa fa-refresh"),
                updates,
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("history")
                    .label(tr!("History"))
                    .icon_class("fa fa-history"),
                move |_| {
                    AptHistory::new()
                        .base_url(base_url.clone())
                        .enable_term_log(true)
                        .into()
                },
            )
            .with_item(
                TabBarItem::new()
                    .key("versions")
                    .label(tr!("Package Versions"))
                    .icon_class("fa fa-list"),
                versions,
            )
            .into()
    }

    fn render_update_list_panel(&self, ctx: &LoadableComponentContext<Self>) -> Html {
        let mut panel = Panel::new()
            .class(FlexFit)
            .border(true)
            .min_width(400)
            .style("flex", "1 1 0");

        // look the entry up on every render, the periodic reload replaces the records
        let selected_entry = lookup_selected_entry(&self.store, self.selected_key.as_ref());

        match &selected_entry {
            Some(UpdateTreeEntry::Node(entry)) => return self.render_node_panel(ctx, entry),
            Some(UpdateTreeEntry::Remote(remote_entry)) => {
                let title: Html = Row::new()
                    .gap(2)
                    .class(AlignItems::Baseline)
                    .with_child(Fa::new(remote_icon(remote_entry.ty, true)))
                    .with_child(remote_entry.remote.clone())
                    .into();

                panel = panel.title(title);
                let versions = PackageVersions::new(remote_entry.remote.clone(), remote_entry.ty)
                    .expected_nodes(remote_entry.node_names.clone());
                match remote_entry.poll_status {
                    RemoteUpdateStatus::Error => {
                        let err = match remote_entry.poll_message.as_deref() {
                            Some(err) => tr!("Could not fetch update status: {0}", err),
                            None => tr!(
                                "Could not fetch update status because the remote could not be reached."
                            ),
                        };
                        panel = panel.with_child(pwt::widget::error_message(&err));
                        panel = panel
                            .with_child(Container::new().padding(2).with_child(tr!(
                                "Showing cached package versions from the last successful refresh."
                            )))
                            .with_child(versions);
                    }
                    RemoteUpdateStatus::Unknown => {
                        panel = panel.with_child(centered_message(
                            tr!("Not polled yet"),
                            tr!("The update status for this remote has not been fetched yet."),
                        ));
                    }
                    RemoteUpdateStatus::Success => {
                        panel = panel.with_child(versions);
                    }
                }
            }
            _ => {
                let title: Html = Row::new()
                    .gap(2)
                    .class(AlignItems::Baseline)
                    .with_child(Fa::new("list"))
                    .with_child(tr!("Update List"))
                    .into();

                panel = panel.title(title).with_child(centered_message(
                    tr!("No node selected"),
                    tr!("Select a node to show available updates."),
                ));
            }
        }

        panel.into()
    }
}

fn centered_message(header: String, msg: String) -> Column {
    Column::new()
        .class(FlexFit)
        .padding(2)
        .class(AlignItems::Center)
        .class(TextAlign::Center)
        .with_child(html! {<h1 class="pwt-font-headline-medium">{header}</h1>})
        .with_child(Container::new().with_child(msg))
}

fn render_update_status_column(tree_entry: &UpdateTreeEntry, expanded: bool) -> Html {
    match tree_entry {
        UpdateTreeEntry::Root => {
            html!()
        }
        UpdateTreeEntry::Remote(remote_info) => render_remote_update_status(remote_info, expanded),
        UpdateTreeEntry::Node(node_info) => render_node_update_status(node_info).into(),
    }
}

fn render_remote_update_status(entry: &RemoteEntry, expanded: bool) -> Html {
    let mut row = Row::new().class(css::AlignItems::Baseline).gap(2);
    // the icons of a collapsed remote stand for its nodes, so the tooltip counts them
    let mut tip = Vec::new();
    match entry.poll_status {
        RemoteUpdateStatus::Success => {
            if !expanded {
                let up_to_date_nodes = entry.number_of_nodes
                    - entry.number_of_updatable_nodes
                    - entry.number_of_failed_nodes;

                if entry.number_of_nodes == up_to_date_nodes {
                    row = row.with_child(render_status_icon(StatusIcon::Ok));
                    tip.push(tr!("All nodes are up to date"));
                } else if entry.number_of_updatable_nodes > 0 {
                    row = row.with_child(render_status_icon(StatusIcon::Updatable));

                    if entry.number_of_failed_nodes > 0 {
                        row = row.with_child(render_status_icon(StatusIcon::Error));
                    }
                } else if entry.number_of_failed_nodes > 0 {
                    row = row.with_child(render_status_icon(StatusIcon::Error));
                }
                if entry.number_of_updatable_nodes > 0 {
                    tip.push(tr!("One node has pending updates"
                        | "{n} nodes have pending updates"
                            % entry.number_of_updatable_nodes));
                }
                if entry.number_of_failed_nodes > 0 {
                    tip.push(tr!("Failed to retrieve the update status of one node"
                        | "Failed to retrieve the update status of {n} nodes"
                            % entry.number_of_failed_nodes));
                }
            }
        }
        RemoteUpdateStatus::Error => {
            row = row.with_child(render_status_icon(StatusIcon::Error));
            if let Some(message) = &entry.poll_message {
                tip.push(tr!("Failed to retrieve update status: {0}", message));
            }
        }
        RemoteUpdateStatus::Unknown => {
            row = row.with_child(render_status_icon(StatusIcon::Unknown));
            tip.push(tr!("The update status has not been fetched yet"));
        }
    }

    if tip.is_empty() {
        return row.into();
    }
    Tooltip::new(row).rich_tip(lines(tip)).into()
}

fn render_node_update_status(entry: &NodeEntry) -> Html {
    let mut row = Row::new().class(css::AlignItems::Baseline).gap(2);

    let tooltip = match classify_node_update(&entry.summary) {
        NodeUpdateState::Failed => {
            row = row.with_child(render_status_icon(StatusIcon::Error));
            if let Some(status) = &entry.summary.status_message {
                tr!("Failed to retrieve update status: {0}", status)
            } else {
                tr!("Unknown error")
            }
        }
        NodeUpdateState::Updatable => {
            row = row.with_child(render_status_icon(StatusIcon::Updatable));
            row = row.with_child(format!("{}", entry.summary.number_of_updates));
            tr!("One update pending" | "{n} updates pending" % entry.summary.number_of_updates)
        }
        NodeUpdateState::UpToDate => {
            row = row.with_child(render_status_icon(StatusIcon::Ok));
            tr!("Up-to-date")
        }
    };

    let mut tip = Column::new().with_child(tooltip);
    if entry.summary.last_refresh > 0 {
        tip = tip.with_child(tr!(
            "Status loaded: {0}",
            render_epoch(entry.summary.last_refresh)
        ));
    }

    Tooltip::new(row).rich_tip(tip).into()
}

fn render_repo_status_column(tree_entry: &UpdateTreeEntry, expanded: bool) -> Html {
    match tree_entry {
        UpdateTreeEntry::Root => {
            html!()
        }
        UpdateTreeEntry::Remote(remote_info) => {
            // Without at least one successfully polled node the repository status is unknown,
            // rather than the default "OK" the aggregation would otherwise fall back to.
            let polled_nodes = remote_info
                .number_of_nodes
                .saturating_sub(remote_info.number_of_failed_nodes);
            if remote_info.poll_status != RemoteUpdateStatus::Success || polled_nodes == 0 {
                render_repo_status_unknown()
            } else if !expanded {
                render_repo_status(remote_info.repo_status)
            } else {
                html!()
            }
        }
        UpdateTreeEntry::Node(node_info) => {
            if node_info.summary.status == NodeUpdateStatus::Error {
                render_repo_status_unknown()
            } else {
                render_repo_status(node_info.summary.repository_status)
            }
        }
    }
}

fn render_repo_status_unknown() -> Html {
    let row = Row::new()
        .class(css::AlignItems::Baseline)
        .gap(2)
        .with_child(render_status_icon(StatusIcon::Unknown));

    Tooltip::new(row)
        .tip(tr!(
            "Repository status unknown, could not fetch update data"
        ))
        .into()
}

fn render_repo_status(status: ProductRepositoryStatus) -> Html {
    let mut row = Row::new().class(css::AlignItems::Baseline).gap(2);

    let tooltip = match status {
        ProductRepositoryStatus::Ok => {
            row = row.with_child(render_status_icon(StatusIcon::Ok));
            tr!("Production-ready enterprise repository enabled")
        }
        ProductRepositoryStatus::NoProductRepository => {
            row = row.with_child(render_status_icon(StatusIcon::Error));
            tr!("No product repository configured")
        }
        ProductRepositoryStatus::MissingSubscriptionForEnterprise => {
            row = row.with_child(render_status_icon(StatusIcon::Warning));
            tr!("Enterprise repository configured, but missing subscription")
        }
        ProductRepositoryStatus::NonProductionReady => {
            row = row.with_child(render_status_icon(StatusIcon::Ok));
            row = row.with_child(render_status_icon(StatusIcon::Warning));
            tr!("Non-production-ready repositories enabled")
        }
        ProductRepositoryStatus::Error => {
            row = row.with_child(render_status_icon(StatusIcon::Error));
            tr!("Error")
        }
    };

    Tooltip::new(row).tip(tooltip).into()
}

fn render_version_column(tree_entry: &UpdateTreeEntry, expanded: bool) -> Html {
    match tree_entry {
        UpdateTreeEntry::Node(node_entry) => node_entry
            .summary
            .product_version(node_entry.ty)
            .unwrap_or_default()
            .into(),
        UpdateTreeEntry::Remote(remote_entry) => {
            let (icon, extra) = match remote_entry.mixed_versions {
                MixedVersions::None => ("", "".to_string()),
                MixedVersions::DifferentMajor => ("times-circle", tr!("major difference")),
                MixedVersions::DifferentMinor => {
                    ("exclamation-triangle", tr!("substantial difference"))
                }
                MixedVersions::DifferentPatch => ("info-circle", tr!("small difference")),
            };
            let version_string = remote_entry.product_version.clone().unwrap_or_default();
            let text = if !expanded {
                match &remote_entry.oldest_version {
                    Some(oldest) => {
                        // TRANSLATORS: The first parameter is the newest version of the product
                        // in a cluster, the second one the oldest.
                        tr!("{0} (oldest: {1})", version_string, oldest)
                    }
                    None => version_string,
                }
            } else {
                extra.clone()
            };
            if icon.len() > 0 {
                let mut tip = Column::new().with_child(extra);
                for (version, count) in &remote_entry.version_counts {
                    tip.add_child(tr!(
                        "{n} node runs {0}" | "{n} nodes run {0}" % *count,
                        version
                    ));
                }
                Tooltip::new(
                    Row::new()
                        .class(css::AlignItems::Baseline)
                        .gap(2)
                        .with_child(text)
                        .with_child(Fa::new(icon)),
                )
                .rich_tip(tip)
                .into()
            } else {
                html! { text }
            }
        }
        _ => "".to_string().into(),
    }
    .into()
}

/// Whether the node can open a shell through PDM, which needs API token support in termproxy, as in
/// the PVE node view. An unknown version gets the benefit of the doubt.
fn shell_supported(node_entry: &NodeEntry) -> bool {
    if node_entry.ty != RemoteType::Pve {
        return true;
    }
    node_entry
        .summary
        .product_version(node_entry.ty)
        .and_then(|version| version.parse::<proxmox_deb_version::Version>().ok())
        .is_none_or(|version| version >= proxmox_deb_version::Version::new("9.1.0", None))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeUpdateState {
    UpToDate,
    Updatable,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RemoteNodeUpdateCounts {
    pub up_to_date: u64,
    pub updatable: u64,
    pub failed: u64,
}

pub(crate) fn classify_node_update(summary: &NodeUpdateSummary) -> NodeUpdateState {
    if summary.status == NodeUpdateStatus::Error {
        NodeUpdateState::Failed
    } else if summary.number_of_updates > 0 {
        NodeUpdateState::Updatable
    } else {
        NodeUpdateState::UpToDate
    }
}

pub(crate) fn count_remote_node_updates(summary: &RemoteUpdateSummary) -> RemoteNodeUpdateCounts {
    let mut counts = RemoteNodeUpdateCounts::default();
    for node in summary.nodes.values() {
        match classify_node_update(node) {
            NodeUpdateState::UpToDate => counts.up_to_date += 1,
            NodeUpdateState::Updatable => counts.updatable += 1,
            NodeUpdateState::Failed => counts.failed += 1,
        }
    }
    counts
}

pub(crate) enum StatusIcon {
    Ok,
    Updatable,
    Error,
    Warning,
    Unknown,
}

pub(crate) fn render_status_icon(icon: StatusIcon) -> Fa {
    let (icon_class, icon_scheme) = match icon {
        StatusIcon::Ok => ("check", FontColor::Success),
        StatusIcon::Error => ("times-circle", FontColor::Error),
        StatusIcon::Warning => ("exclamation-triangle", FontColor::Warning),
        StatusIcon::Updatable => ("refresh", FontColor::Primary),
        StatusIcon::Unknown => ("question-circle-o", FontColor::Primary),
    };

    Fa::new(icon_class).class(icon_scheme)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdm_api_types::remote_updates::{PackageVersion, RemoteUpdateSummary};

    fn summary(version: &str) -> UpdateSummary {
        let mut summary = UpdateSummary::default();
        let mut remote = RemoteUpdateSummary {
            nodes: Default::default(),
            remote_type: RemoteType::Pve,
            status: RemoteUpdateStatus::Success,
            status_message: None,
        };
        remote.nodes.insert(
            "n1".into(),
            NodeUpdateSummary {
                kernel: None,
                number_of_updates: 0,
                last_refresh: 100,
                versions_last_refresh: None,
                status: NodeUpdateStatus::Success,
                status_message: None,
                versions: vec![PackageVersion {
                    package: "pve-manager".into(),
                    version: version.into(),
                }],
                repository_status: ProductRepositoryStatus::Ok,
            },
        );
        summary.remotes.insert("r1".into(), remote);
        summary
    }

    #[test]
    fn selected_entry_follows_refreshed_store() {
        let store = TreeStore::new();
        let key = Some(Key::from("/r1/n1"));
        store
            .write()
            .update_root_tree(build_store_from_response(summary("9.0.0")));
        let Some(UpdateTreeEntry::Node(node)) = lookup_selected_entry(&store, key.as_ref()) else {
            panic!("missing node");
        };
        assert!(!shell_supported(&node));
        store
            .write()
            .update_root_tree(build_store_from_response(summary("9.1.0")));
        let Some(UpdateTreeEntry::Node(node)) = lookup_selected_entry(&store, key.as_ref()) else {
            panic!("missing refreshed node");
        };
        assert!(shell_supported(&node));
        assert!(lookup_selected_entry(&store, None).is_none());
        store
            .write()
            .update_root_tree(build_store_from_response(UpdateSummary::default()));
        assert!(lookup_selected_entry(&store, key.as_ref()).is_none());
    }
}
