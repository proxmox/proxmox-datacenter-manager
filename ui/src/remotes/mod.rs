mod certificate_grid;

pub(crate) mod connection_attempt;

mod wizard_page_connect;
use wizard_page_connect::WizardPageConnect;

mod wizard_page_nodes;
use wizard_page_nodes::WizardPageNodes;

mod wizard_page_summary;
pub use wizard_page_summary::WizardPageSummary;

mod wizard_page_info;
pub use wizard_page_info::WizardPageInfo;

mod add_wizard;
pub use add_wizard::AddWizard;

mod node_url_list;
pub use node_url_list::NodeUrlList;

mod edit_remote;

mod cert_check_window;
pub use cert_check_window::RemoteCertCheck;

mod config;
pub use config::{RemoteConfigPanel, create_remote};

mod tasks;
pub use tasks::RemoteTaskList;

mod package_versions;
use package_versions::PackageVersions;

pub(crate) mod updates;
pub use updates::UpdateTree;
pub(crate) use updates::{highest_product_version, render_update_list};

mod remove_remote;

mod firewall;
pub use firewall::FirewallTree;

mod auto_installer;
use auto_installer::AutoInstallerPanel;

use yew::{Html, function_component};

use pwt::prelude::*;
use pwt::{
    css::ColorScheme,
    props::StorageLocation,
    state::NavigationContainer,
    widget::{
        AlertDialog, Button, Column, Container, MessageBox, MiniScrollMode, Row, TabBarItem,
        TabPanel, Tooltip,
    },
};

use proxmox_yew_comp::{AclContext, ConfirmButton, Status};

use pdm_api_types::resource::RemoteStatus;
use pdm_api_types::{
    NodePowerCommand, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY, PRIV_SYS_AUDIT,
    PRIV_SYS_POWER_MANAGEMENT,
};

#[derive(Clone, PartialEq, Properties)]
pub(crate) struct NodePowerProps {
    pub remote: AttrValue,
    #[prop_or_default]
    pub node: Option<AttrValue>,
    #[prop_or_default]
    pub offline: bool,
}

fn node_power_copy(command: NodePowerCommand, remote: &str, node: Option<&str>) -> (Html, Html) {
    let (question, notice) = match (command, node) {
        (NodePowerCommand::Reboot, Some(n)) => (
            tr!(
                "Are you sure you want to reboot node '{0}' of remote '{1}'?",
                n,
                remote
            ),
            tr!(
                "Node '{0}' of remote '{1}' is rebooting and unreachable until it is back up.",
                n,
                remote
            ),
        ),
        (NodePowerCommand::Shutdown, Some(n)) => (
            tr!(
                "Are you sure you want to shut down node '{0}' of remote '{1}'?",
                n,
                remote
            ),
            tr!(
                "Node '{0}' of remote '{1}' is shutting down and unreachable until it is started again.",
                n,
                remote
            ),
        ),
        (NodePowerCommand::Reboot, None) => (
            tr!(
                "Are you sure you want to reboot the Proxmox Backup Server of remote '{0}'?",
                remote
            ),
            tr!(
                "The Proxmox Backup Server of remote '{0}' is rebooting. The remote is unreachable until it is back up.",
                remote
            ),
        ),
        (NodePowerCommand::Shutdown, None) => (
            tr!(
                "Are you sure you want to shut down the Proxmox Backup Server of remote '{0}'?",
                remote
            ),
            tr!(
                "The Proxmox Backup Server of remote '{0}' is shutting down. The remote is unreachable until it is started again.",
                remote
            ),
        ),
    };
    let guests = node.is_some().then(|| {
        tr!("Proxmox VE first shuts down the guests on the node, and stops those that do not shut down in time. Guests managed by HA are handled according to the HA shutdown policy, which can also migrate them.")
    });
    let no_restart = (command == NodePowerCommand::Shutdown)
        .then(|| tr!("Proxmox Datacenter Manager cannot start it again."));
    let endpoint = node.is_some().then(|| {
        tr!("If the node is the only endpoint of the remote, the whole remote is unreachable meanwhile, and its resources keep showing their last known state.")
    });
    let confirm = crate::renderer::lines(std::iter::once(question).chain(guests).chain(no_restart))
        .gap(2)
        .into();
    let notice = crate::renderer::lines(std::iter::once(notice).chain(endpoint))
        .gap(2)
        .into();
    (confirm, notice)
}

/// Reboot and Shutdown [`ConfirmButton`]s for a Proxmox VE node or Proxmox Backup Server remote.
#[function_component]
pub(crate) fn RemoteNodePowerTools(props: &NodePowerProps) -> Html {
    let dialog = use_state(|| None::<Result<NodePowerCommand, String>>);
    let sending = use_state(|| false);
    let acl = use_context::<AclContext>();
    let (remote, node) = (props.remote.as_str(), props.node.as_deref());
    let acl_path: &[&str] = match node {
        Some(n) => &["resource", remote, "node", n],
        None => &["resource", remote],
    };
    let may_power = acl
        .as_ref()
        .is_some_and(|a| a.check_privs(acl_path, PRIV_SYS_POWER_MANAGEMENT));
    let blocked = crate::pve::blocked_reason((!may_power).then_some("Sys.PowerManagement"), None)
        .or_else(|| props.offline.then(|| tr!("The node is offline")));

    let run = Callback::from({
        let (dialog, sending) = (dialog.clone(), sending.clone());
        let (remote, node) = (props.remote.clone(), props.node.clone());
        move |command: NodePowerCommand| {
            let (dialog, sending) = (dialog.clone(), sending.clone());
            let (remote, node) = (remote.clone(), node.clone());
            sending.set(true);
            wasm_bindgen_futures::spawn_local(async move {
                let client = crate::pdm_client();
                let res = match &node {
                    Some(n) => client.pve_node_power_command(&remote, n, command).await,
                    None => client.pbs_node_power_command(&remote, command).await,
                };
                sending.set(false);
                dialog.set(Some(
                    res.map(|()| command).map_err(|e| crate::error_text(&e)),
                ));
            });
        }
    });

    let meta = |cmd: NodePowerCommand| match cmd {
        NodePowerCommand::Reboot => (tr!("Reboot"), "fa pwt-color-warning fa-undo"),
        NodePowerCommand::Shutdown => (tr!("Shutdown"), "fa pwt-color-error fa-power-off"),
    };
    let button = |command: NodePowerCommand| -> Html {
        let (label, icon) = meta(command);
        Tooltip::new(
            ConfirmButton::new(label)
                .dangerous(true)
                .disabled(blocked.is_some() || *sending)
                .confirm_message(node_power_copy(command, remote, node).0)
                .on_activate(run.reform(move |_| command))
                .class(ColorScheme::Neutral)
                .icon_class(icon),
        )
        .tip(blocked.clone())
        .into()
    };

    let dialog_view: Option<Html> = (*dialog).as_ref().map(|res| {
        let dialog = dialog.clone();
        match res {
            Ok(cmd) => MessageBox::new(meta(*cmd).0, node_power_copy(*cmd, remote, node).1)
                .icon_class("fa fa-info-circle")
                .on_close(move |_| dialog.set(None))
                .into(),
            Err(err) => AlertDialog::new(err.clone())
                .title(tr!("Error"))
                .on_close(move |_: ()| dialog.set(None))
                .into(),
        }
    });

    html! { <>{button(NodePowerCommand::Reboot)}{button(NodePowerCommand::Shutdown)}{dialog_view}</> }
}

#[derive(Clone, PartialEq, Properties)]
pub(crate) struct DisabledRemoteProps {
    pub remote: AttrValue,
}

#[derive(Clone, Copy, PartialEq)]
enum DisabledDialog {
    Edit,
    Move,
}

/// The panel of a disabled remote, which is not queried and so has nothing else to show.
#[function_component]
pub(crate) fn DisabledRemote(props: &DisabledRemoteProps) -> Html {
    let dialog_state = use_state(|| None::<DisabledDialog>);
    let catalog = use_context::<crate::folders::FolderCatalog>().unwrap_or_default();
    let acl = use_context::<AclContext>();
    let may_edit = acl
        .as_ref()
        .is_some_and(|acl| acl.check_privs(&["resource", &props.remote], PRIV_RESOURCE_MODIFY));
    let may_move = acl
        .as_ref()
        .is_some_and(|acl| crate::folders::may_move_remote(&catalog, acl, &props.remote));

    let dialog = match (*dialog_state, &acl) {
        (Some(DisabledDialog::Edit), _) => {
            let dialog_state = dialog_state.clone();
            Some(
                edit_remote::EditRemote::new(&props.remote)
                    .on_done(move |_| dialog_state.set(None))
                    .into(),
            )
        }
        (Some(DisabledDialog::Move), Some(acl)) if may_move => {
            let dialog_state = dialog_state.clone();
            Some(crate::folders::move_dialog(
                &catalog,
                acl,
                &props.remote,
                crate::folders::MoveTarget::Picked,
                Callback::from(move |()| dialog_state.set(None)),
            ))
        }
        _ => None,
    };

    let actions = Row::new()
        .gap(2)
        .with_child(
            Tooltip::new(
                Button::new(tr!("Edit"))
                    .class(ColorScheme::Primary)
                    .disabled(!may_edit)
                    .on_activate({
                        let dialog_state = dialog_state.clone();
                        move |_| dialog_state.set(Some(DisabledDialog::Edit))
                    }),
            )
            .tip((!may_edit).then(|| tr!("Requires the {0} privilege", "Resource.Modify"))),
        )
        .with_optional_child(may_move.then(|| {
            Button::new(tr!("Move")).on_activate({
                let dialog_state = dialog_state.clone();
                move |_| dialog_state.set(Some(DisabledDialog::Move))
            })
        }));

    Column::new()
        .class(pwt::css::FlexFit)
        .class(pwt::css::AlignItems::Center)
        .class(pwt::css::JustifyContent::Center)
        .gap(2)
        .with_child(Container::new().with_child(crate::renderer::empty_state(
            "ban",
            tr!("Remote '{0}' is disabled.", props.remote),
            None,
        )))
        .with_child(actions)
        .with_optional_child(dialog)
        .into()
}

/// Icon status and label for a remote's state, shared across the dashboard map and remote list.
pub(crate) fn remote_status_display(status: &RemoteStatus) -> (Status, String) {
    match status {
        RemoteStatus::Good => (Status::Success, tr!("OK")),
        RemoteStatus::Warning => (Status::Warning, tr!("Degraded")),
        RemoteStatus::Error => (Status::Error, tr!("Failed")),
        RemoteStatus::Unknown => (Status::Unknown, tr!("Unknown")),
    }
}

#[function_component(RemotesPanel)]
pub fn system_configuration() -> Html {
    let acl = use_context::<AclContext>();
    let may = |check: fn(&AclContext) -> bool| acl.as_ref().is_some_and(check);

    let mut panel = TabPanel::new()
        .state_id(StorageLocation::session("RemotesPanelState"))
        .class(pwt::css::FlexFit)
        .router(true)
        .scroll_mode(MiniScrollMode::Arrow)
        .with_item_builder(
            TabBarItem::new()
                .key("configuration")
                .label(tr!("Configuration"))
                .icon_class("fa fa-cogs"),
            |tab| {
                yew::props!(RemoteConfigPanel {
                    visible: tab.visible
                })
                .into()
            },
        );
    if may(|acl| acl.check_privs(&["access", "acl"], pdm_api_types::PRIV_ACCESS_MODIFY)) {
        panel.add_item_builder(
            TabBarItem::new()
                .key("folders")
                .label(tr!("Folders"))
                .icon_class("fa fa-folder"),
            |_| html! {<crate::folders::FolderManager/>},
        );
    }
    panel.add_item_builder(
        TabBarItem::new()
            .key("tasks")
            .label(tr!("Tasks"))
            .icon_class("fa fa-book"),
        |_| RemoteTaskList::new().into(),
    );

    // the server refuses the update summary without the privilege on any resource
    if may(|acl| acl.any_privs_below(&["resource"], PRIV_RESOURCE_AUDIT)) {
        panel.add_item_builder(
            TabBarItem::new()
                .key("updates")
                .label(tr!("Updates"))
                .icon_class("fa fa-refresh"),
            |_| UpdateTree::new().into(),
        );
    }

    panel.add_item_builder(
        TabBarItem::new()
            .key("firewall")
            .label(tr!("Firewall"))
            .icon_class("fa fa-shield"),
        |_| FirewallTree::new().into(),
    );

    // all lists of the automated installations need the privilege
    if may(|acl| acl.check_privs(&["system", "auto-installation"], PRIV_SYS_AUDIT)) {
        panel.add_item_builder(
            TabBarItem::new()
                .key("auto-installer")
                .label(tr!("Automated Installations"))
                .icon_class("fa fa-cubes"),
            |_| AutoInstallerPanel::default().into(),
        );
    }

    NavigationContainer::new().with_child(panel).into()
}
