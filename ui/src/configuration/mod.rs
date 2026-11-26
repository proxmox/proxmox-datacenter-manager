use permission_path_selector::PermissionPathSelector;
use pwt::prelude::*;
use pwt::props::StorageLocation;
use pwt::state::NavigationContainer;
use pwt::widget::{Container, MiniScrollMode, Panel, TabBarItem, TabPanel};

use proxmox_yew_comp::configuration::TimePanel;
use proxmox_yew_comp::configuration::{DnsPanel, NetworkView};
use proxmox_yew_comp::tfa::TfaView;
use proxmox_yew_comp::{AclContext, AclEdit, AclView, AuthView, TokenPanel, UserPanel};

use pdm_api_types::{PRIV_ACCESS_MODIFY, PRIV_SYS_AUDIT};

mod options;
use options::OptionsPanel;

mod permission_path_selector;
pub(crate) use permission_path_selector::path_candidate;
mod webauthn;
pub use webauthn::WebauthnPanel;

pub mod subscription_assign;
pub mod subscription_keys;
pub mod subscription_panel;
pub mod subscription_registry;

pub mod views;

#[function_component(SystemConfiguration)]
pub fn system_configuration() -> Html {
    let acl = use_context::<AclContext>();
    // the server refuses the node configuration that the options show without the privilege
    let may_audit_system = acl
        .as_ref()
        .is_some_and(|acl| acl.check_privs(&["system"], PRIV_SYS_AUDIT));
    let (may_audit_dns, may_audit_network) = network_audit_privs(acl.as_ref());
    let network_time_label = if may_audit_dns || may_audit_network {
        // TRANSLATORS: As in "Network and Time system configuration"
        tr!("Network/Time")
    } else {
        tr!("Time")
    };

    let mut panel = TabPanel::new()
        .state_id(StorageLocation::session("SystemConfigurationState"))
        //.title(tr!("Configuration") + ": " + &tr!("System"))
        .class(pwt::css::FlexFit)
        .router(true)
        .scroll_mode(MiniScrollMode::Arrow)
        .with_item_builder(
            TabBarItem::new()
                .key("network")
                .label(network_time_label)
                .icon_class("fa fa-exchange"),
            |_| html! { <NetworkTimePanel/> },
        )
        .with_item_builder(
            TabBarItem::new()
                .key("webauthn")
                .label(tr!("WebAuthn TFA"))
                .icon_class("fa fa-sliders"),
            |_| html! { <WebauthnPanel/> },
        );

    if may_audit_system {
        panel.add_item_builder(
            TabBarItem::new()
                .key("options")
                .label(tr!("Options"))
                .icon_class("fa fa-gear"),
            |_| html! { <OptionsPanel/> },
        );
    }

    NavigationContainer::new().with_child(panel).into()
}

pub(crate) fn with_permission_editors(
    view: AclView,
    selector: impl pwt::props::FieldBuilder,
    default_role: &'static str,
) -> AclView {
    let edit = AclEdit::new(tr!("Path"), selector).default_role(default_role);
    view.with_acl_edit_menu_entry(
        tr!("User Permission"),
        "fa fa-fw fa-user",
        edit.clone().use_tokens(false),
    )
    .with_acl_edit_menu_entry(
        tr!("Token Permission"),
        "fa fa-fw fa-user-o",
        edit.use_tokens(true),
    )
}

#[function_component(AccessControl)]
pub fn access_control() -> Html {
    let user_management_revision = use_mut_ref(|| 0usize);
    let may_modify_users = use_context::<AclContext>()
        .is_some_and(|acl| acl.check_privs(&["access", "users"], PRIV_ACCESS_MODIFY));

    let panel = TabPanel::new()
        .state_id(StorageLocation::session("AccessControlState"))
        //.title(tr!("Configuration") + ": " + &tr!("Access Control"))
        .class(pwt::css::FlexFit)
        .router(true)
        .scroll_mode(MiniScrollMode::Arrow)
        .with_item_builder(
            TabBarItem::new()
                .key("user-management")
                .icon_class("fa fa-user")
                .label(tr!("User Management")),
            move |s| {
                if s.visible {
                    let mut guard = user_management_revision.borrow_mut();
                    *guard = (*guard).wrapping_add(1);
                }
                Container::new()
                    .class("pwt-content-spacer")
                    .class(pwt::css::FlexFit)
                    .with_child(
                        UserPanel::new()
                            .product_realm(AttrValue::from("pdm"))
                            .readonly(!may_modify_users),
                    )
                    // forces a reload when the tab becomes visible again
                    .key(format!(
                        "user-management-{}",
                        *user_management_revision.borrow()
                    ))
                    .into()
            },
        )
        .with_item_builder(
            TabBarItem::new()
                .key("api-tokens")
                .icon_class("fa fa-user-o")
                .label(tr!("API Tokens")),
            |_| {
                Container::new()
                    .class("pwt-content-spacer")
                    .class(pwt::css::FlexFit)
                    .with_child(TokenPanel::new())
                    .into()
            },
        )
        .with_item_builder(
            TabBarItem::new()
                .key("two-factor")
                .icon_class("fa fa-key")
                .label(tr!("Two Factor Authentication")),
            |_| {
                Container::new()
                    .class("pwt-content-spacer")
                    .class(pwt::css::FlexFit)
                    .with_child(TfaView::new())
                    .into()
            },
        )
        .with_item_builder(
            TabBarItem::new()
                .key("permissions")
                .icon_class("fa fa-unlock")
                .label(tr!("Permissions")),
            move |_| {
                Container::new()
                    .class("pwt-content-spacer")
                    .class(pwt::css::FlexFit)
                    .with_child(with_permission_editors(
                        AclView::new(),
                        PermissionPathSelector::new(),
                        "Auditor",
                    ))
                    .into()
            },
        )
        .with_item_builder(
            TabBarItem::new()
                .key("realms")
                .icon_class("fa fa-address-book-o")
                .label(tr!("Realms")),
            |_| {
                AuthView::new()
                    .ldap_base_url("/config/access/ldap")
                    .ad_base_url("/config/access/ad")
                    .openid_base_url("/config/access/openid")
                    .into()
            },
        );

    NavigationContainer::new().with_child(panel).into()
}

fn network_audit_privs(acl: Option<&AclContext>) -> (bool, bool) {
    let may_audit_dns =
        acl.is_some_and(|acl| acl.check_privs(&["system", "network", "dns"], PRIV_SYS_AUDIT));
    let may_audit_network = acl
        .is_some_and(|acl| acl.check_privs(&["system", "network", "interfaces"], PRIV_SYS_AUDIT));
    (may_audit_dns, may_audit_network)
}

#[function_component(NetworkTimePanel)]
pub fn create_network_time_panel() -> Html {
    let acl = use_context::<AclContext>();
    let (may_audit_dns, may_audit_network) = network_audit_privs(acl.as_ref());

    Container::new()
        .class("pwt-content-spacer")
        .class(pwt::css::FlexFit)
        .with_child(
            Panel::new()
                .title(tr!("Time"))
                .with_child(html! { <TimePanel/> }),
        )
        .with_optional_child(may_audit_dns.then(|| {
            Panel::new()
                .title(tr!("DNS"))
                .with_child(html! { <DnsPanel/> })
        }))
        .with_optional_child(may_audit_network.then(|| {
            Panel::new()
                .min_height(200)
                .class(pwt::css::FlexFit)
                .title(tr!("Network Interfaces"))
                .with_child(NetworkView::new())
        }))
        .into()
}
