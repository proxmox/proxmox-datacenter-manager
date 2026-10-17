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

mod remove_remote;

mod firewall;
pub use firewall::FirewallTree;

mod auto_installer;
use auto_installer::AutoInstallerPanel;

use yew::{Html, function_component};

use pwt::prelude::*;
use pwt::{
    props::StorageLocation,
    state::NavigationContainer,
    widget::{MiniScrollMode, TabBarItem, TabPanel},
};

use proxmox_yew_comp::{AclContext, Status};

use pdm_api_types::resource::RemoteStatus;
use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_SYS_AUDIT};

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
            |_| RemoteConfigPanel::new().into(),
        )
        .with_item_builder(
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
