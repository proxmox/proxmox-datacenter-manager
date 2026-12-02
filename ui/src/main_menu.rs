use std::collections::BTreeMap;
use std::rc::Rc;

use html::IntoPropValue;
use yew::virtual_dom::{Key, VComp, VNode};

use pwt::css::{self, Display, FlexFit};
use pwt::prelude::*;
use pwt::props::StorageLocation;
use pwt::state::{NavigationContextExt, Selection};
use pwt::widget::nav::{Menu, MenuItem, NavigationDrawer};
use pwt::widget::{Container, Panel, Row, SelectionView, SelectionViewRenderInfo};

use proxmox_yew_comp::{AclContext, XTermJs};

use pdm_api_types::remotes::RemoteType;
use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_SYS_AUDIT, PRIV_SYS_CONSOLE, PRIV_SYS_MODIFY};

use crate::ceph::CephView;
use crate::configuration::subscription_panel::SubscriptionPanel;
use crate::configuration::subscription_registry::SubscriptionRegistryProps;
use crate::configuration::views::ViewGrid;
use crate::dashboard::view::View;
use crate::folders::{FolderCatalog, FolderInventory, FolderUnavailable, folder_route_path};
use crate::guests::GuestPanel;
use crate::remotes::{DisabledRemote, RemotesPanel};
use crate::renderer::remote_icon;
use crate::sdn::ZoneTree;
use crate::sdn::evpn::EvpnPanel;
use crate::{AccessControl, CertificatesPanel, ServerAdministration, SystemConfiguration};

use pwt_macros::builder;

#[derive(Clone, PartialEq, Properties)]
#[builder]
pub struct MainMenu {
    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    pub username: Option<AttrValue>,

    #[builder]
    #[prop_or_default]
    pub catalog: FolderCatalog,

    #[builder]
    #[prop_or_default]
    pub view_list: Rc<Vec<String>>,
}

impl MainMenu {
    pub fn new() -> Self {
        yew::props!(Self {})
    }
}

pub enum Msg {
    Select(Key),
    UpdateAcl(AclContext),
}

pub struct PdmMainMenu {
    active: Key,
    menu_selection: Selection,
    acl_context: AclContext,
    _acl_context_listener: ContextHandle<AclContext>,
}

fn register_view(
    menu: &mut Menu,
    view: &mut SelectionView,
    text: impl Into<String>,
    id: &str,
    icon_class: impl IntoPropValue<Option<AttrValue>>,
    renderer: impl 'static + Fn(&SelectionViewRenderInfo) -> Html,
) {
    view.add_builder(id, renderer);
    menu.add_item(
        MenuItem::new(text.into())
            .key(id.to_string())
            .icon_class(icon_class),
    );
}

fn register_submenu(
    menu: &mut Menu,
    view: &mut SelectionView,
    item: MenuItem,
    id: &str,
    renderer: impl 'static + Fn(&SelectionViewRenderInfo) -> Html,
    submenu: Menu,
) {
    view.add_builder(id, renderer);
    let mut item = item.key(id.to_string());
    // an empty submenu would still show an expander
    if !submenu.children.is_empty() {
        item.set_submenu(submenu);
    }
    menu.add_item(item);
}

/// Collapse sibling folders by default in a fleet with more remotes than this.
const COLLAPSE_FOLDERS_ABOVE_REMOTES: usize = 20;

fn folder_menu(
    parent: Option<&str>,
    catalog: &FolderCatalog,
    members: &mut BTreeMap<Option<String>, Menu>,
    content: &mut SelectionView,
) -> Menu {
    let mut menu = Menu::new();
    add_folder_entries(&mut menu, parent, "", catalog, members, content);
    menu
}

/// Add the folders below `parent` and the remotes filed in it to `menu`, with `prefix` before the
/// names of the folders. A folder the caller may not read gets no entry: what lies below it takes
/// its place, its folders labeled with their path from there.
fn add_folder_entries(
    menu: &mut Menu,
    parent: Option<&str>,
    prefix: &str,
    catalog: &FolderCatalog,
    members: &mut BTreeMap<Option<String>, Menu>,
    content: &mut SelectionView,
) {
    let collapse = catalog.subfolders(parent).count() > 1
        && catalog.remotes().len() > COLLAPSE_FOLDERS_ABOVE_REMOTES;
    for folder in catalog.subfolders(parent) {
        if !folder.openable() {
            let prefix = format!("{prefix}{}/", folder.name());
            add_folder_entries(
                menu,
                Some(folder.path()),
                &prefix,
                catalog,
                members,
                content,
            );
            continue;
        }
        let children = folder_menu(Some(folder.path()), catalog, members, content);
        let route = folder.route();
        let mut item = MenuItem::new(format!("{prefix}{}", folder.name()))
            .key(route.clone())
            .icon_class("fa fa-fw fa-folder")
            .default_collapsed(collapse);
        if !children.children.is_empty() {
            item.set_submenu(children);
        }
        menu.add_item(item);
        let path = folder.path().to_owned();
        content.add_builder(route, move |info| {
            if !info.visible {
                return Html::default();
            }
            html! { <FolderInventory key={path.clone()} path={path.clone()} /> }
        });
    }
    if let Some(remotes) = members.remove(&parent.map(str::to_owned)) {
        menu.children.extend(remotes.children);
    }
}

/// An entry for a folder route that has no menu entry, as the navigation would otherwise drop the
/// route and open the dashboard instead of telling why the folder does not open.
fn unavailable_folder(
    route: &str,
    catalog: &FolderCatalog,
    content: &mut SelectionView,
) -> Option<MenuItem> {
    let path = folder_route_path(route)?;
    if catalog.openable(&path) {
        return None;
    }
    let item = MenuItem::new(path.clone())
        .key(route.to_owned())
        .icon_class("fa fa-fw fa-folder-o");
    content.add_builder(
        route,
        move |_| html! { <FolderUnavailable path={path.clone()} /> },
    );
    Some(item)
}

impl Component for PdmMainMenu {
    type Message = Msg;
    type Properties = MainMenu;

    fn create(ctx: &Context<Self>) -> Self {
        let (acl_context, acl_context_listener) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .expect("acl context not present");

        Self {
            active: Key::from("dashboard"),
            menu_selection: Selection::new(),
            acl_context,
            _acl_context_listener: acl_context_listener,
        }
    }

    fn update(&mut self, _ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::Select(key) => {
                self.active = key;
                true
            }
            Msg::UpdateAcl(acl_context) => {
                self.acl_context = acl_context;
                true
            }
        }
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let scope = ctx.link().clone();
        let props = ctx.props();

        let route_view = match ctx.link().nav_context() {
            Some(nav) => match nav.path().split_once("-") {
                Some(("view", view)) => Some(view.to_string()),
                _ => None,
            },
            None => None,
        };

        let mut content = SelectionView::new()
            .class(FlexFit)
            .selection(self.menu_selection.clone());

        let mut menu = Menu::new();

        register_view(
            &mut menu,
            &mut content,
            tr!("Dashboard"),
            "dashboard",
            Some("fa fa-tachometer"),
            {
                let has_views = !props.view_list.is_empty();
                move |_| View::new(None).has_views(has_views).into()
            },
        );

        let mut views = Menu::new();

        let mut found = false;

        for view in props.view_list.iter() {
            let view = view.to_string();
            if route_view.as_ref() == Some(&view) {
                found = true;
            }
            register_view(
                &mut views,
                &mut content,
                view.clone(),
                &format!("view-{view}"),
                Some("fa fa-plus-square-o"),
                move |_| View::new(Some(view.clone().into())).into(),
            );
        }

        if let (false, Some(view)) = (found, route_view) {
            register_view(
                &mut views,
                &mut content,
                view.clone(),
                &format!("view-{view}"),
                Some("fa fa-plus-square-o"),
                move |_| View::new(Some(view.clone().into())).into(),
            );
        }

        register_submenu(
            &mut menu,
            &mut content,
            MenuItem::new(tr!("Views")).icon_class("fa fa-th-large"),
            "views",
            move |_| ViewGrid::new().into(),
            views,
        );

        if self
            .acl_context
            .check_privs(&["system", "notes"], PRIV_SYS_AUDIT)
        {
            let allow_editing = self
                .acl_context
                .check_privs(&["system", "notes"], PRIV_SYS_MODIFY);

            register_view(
                &mut menu,
                &mut content,
                tr!("Notes"),
                "notes",
                Some("fa fa-sticky-note-o"),
                move |_| {
                    Container::new()
                        .class("pwt-content-spacer")
                        .class(pwt::css::FlexFit)
                        .with_child(crate::widget::config_notes(
                            "/config/notes".into(),
                            None,
                            allow_editing,
                        ))
                        .into()
                },
            )
        }

        let mut config_submenu = Menu::new();

        register_view(
            &mut config_submenu,
            &mut content,
            tr!("Access Control"),
            "access",
            Some("fa fa-key"),
            |_| html! {<AccessControl/>},
        );

        // the ACME domains need System.Audit on /system, all else but viewing the certificate needs
        // System.Modify on /system/certificates
        if self.acl_context.check_privs(&["system"], PRIV_SYS_AUDIT)
            || self
                .acl_context
                .check_privs(&["system", "certificates"], PRIV_SYS_MODIFY)
        {
            register_view(
                &mut config_submenu,
                &mut content,
                tr!("Certificates"),
                "certificates",
                Some("fa fa-certificate"),
                |_| html! {<CertificatesPanel/>},
            );
        }

        register_view(
            &mut config_submenu,
            &mut content,
            tr!("Subscription"),
            "subscription",
            Some("fa fa-support"),
            |_| {
                Panel::new()
                    .class(css::FlexFit)
                    .title(tr!("Subscription"))
                    .with_child(SubscriptionPanel::new())
                    .into()
            },
        );

        register_submenu(
            &mut menu,
            &mut content,
            MenuItem::new(tr!("Configuration")).icon_class("fa fa-gears"),
            "configuration",
            |_| html! { <SystemConfiguration/> },
            config_submenu,
        );

        if self.acl_context.check_privs(&["system"], PRIV_SYS_AUDIT) {
            register_view(
                &mut menu,
                &mut content,
                tr!("Subscription Registry"),
                "subscription-registry",
                Some("fa fa-id-card"),
                |_| SubscriptionRegistryProps::new().into(),
            );
        }

        let mut admin_submenu = Menu::new();

        if self.acl_context.check_privs(&["system"], PRIV_SYS_CONSOLE) {
            register_view(
                &mut admin_submenu,
                &mut content,
                tr!("Shell"),
                "shell",
                Some("fa fa-terminal"),
                |_| XTermJs::new().into(),
            );
        }

        let username = ctx.props().username.clone();
        let audit_system_log = self
            .acl_context
            .check_privs(&["system", "log"], PRIV_SYS_AUDIT);
        register_submenu(
            &mut menu,
            &mut content,
            MenuItem::new(tr!("Administration")).icon_class("fa fa-wrench"),
            "administration",
            move |_| {
                ServerAdministration::new()
                    .username(username.clone())
                    .audit_system_log(audit_system_log)
                    .into()
            },
            admin_submenu,
        );

        // The server refuses the guest list and SDN to users without Resource.Audit on any
        // resource (the privilege on a single guest is enough), and lists no Ceph cluster to them.
        let may_audit_resources = self
            .acl_context
            .any_privs_below(&["resource"], PRIV_RESOURCE_AUDIT);

        if may_audit_resources {
            let mut sdn_submenu = Menu::new();

            register_view(
                &mut sdn_submenu,
                &mut content,
                tr!("EVPN"),
                "evpn",
                Some("fa fa-sitemap"),
                |_| EvpnPanel::new().into(),
            );

            register_submenu(
                &mut menu,
                &mut content,
                MenuItem::new(tr!("SDN")).icon_class("fa fa-sdn"),
                "sdn",
                |_| ZoneTree::new().into(),
                sdn_submenu,
            );

            register_view(
                &mut menu,
                &mut content,
                tr!("Ceph"),
                "ceph",
                Some("fa fa-ceph"),
                |_| CephView::new().into(),
            );

            register_view(
                &mut menu,
                &mut content,
                tr!("Guests"),
                "guests",
                Some("fa fa-desktop"),
                |_| GuestPanel::new().into(),
            );
        }

        let catalog = &props.catalog;
        let mut members = BTreeMap::new();
        for remote in catalog.remotes() {
            register_view(
                members
                    .entry(remote.folder.clone())
                    .or_insert_with(Menu::new),
                &mut content,
                &remote.id,
                &format!("remote-{}", remote.id),
                Some(if remote.disabled {
                    "fa fa-fw fa-ban".to_string()
                } else {
                    format!("fa fa-fw fa-{}", remote_icon(remote.ty, remote.cluster))
                }),
                {
                    let remote = remote.clone();
                    move |_| match remote.ty {
                        _ if remote.disabled => html! {
                            <DisabledRemote remote={remote.id.clone()} />
                        },
                        RemoteType::Pve => crate::pve::PveRemote::new(remote.id.clone()).into(),
                        RemoteType::Pbs => crate::pbs::PbsRemote::new(remote.id.clone()).into(),
                    }
                },
            );
        }

        let mut remote_submenu = folder_menu(None, catalog, &mut members, &mut content);
        // a remote filed in a folder that is missing from the configuration still needs an entry
        for remotes in members.into_values() {
            remote_submenu.children.extend(remotes.children);
        }
        if let Some(nav) = ctx.link().nav_context() {
            if let Some(item) = unavailable_folder(&nav.path(), catalog, &mut content) {
                remote_submenu.add_item(item);
            }
        }
        register_submenu(
            &mut menu,
            &mut content,
            MenuItem::new(tr!("Remotes"))
                .icon_class("fa fa-server")
                .trailing(props.catalog.indicator()),
            "remotes",
            |_| {
                Container::new()
                    .class("pwt-content-spacer")
                    .class(pwt::css::FlexFit)
                    .with_child(html! {<RemotesPanel/>})
                    .into()
            },
            remote_submenu,
        );

        let drawer = NavigationDrawer::new(menu)
            .aria_label("Datacenter Manager")
            .class("pwt-border-end")
            .class(css::Flex::None)
            .width(275)
            .router(true)
            .state_id(StorageLocation::local("PdmMainMenuState"))
            .default_active(self.active.to_string())
            .selection(self.menu_selection.clone())
            .on_select(Callback::from(move |id: Option<Key>| {
                let id = id.unwrap_or_else(|| Key::from(""));
                scope.send_message(Msg::Select(id))
            }));

        Container::new()
            .class(Display::Flex)
            .class(FlexFit)
            .with_child(
                Row::new()
                    .class(FlexFit)
                    .with_child(drawer)
                    .with_child(content),
            )
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::test_catalog;
    use pwt::widget::nav::MenuEntry;
    use serde_json::json;

    #[test]
    fn folders_without_access_give_way_to_the_folders_below() {
        let catalog = test_catalog(json!({
            "folders": [
                {"folder": "europe", "ancestor-only": true},
                {"folder": "europe/austria", "ancestor-only": true},
                {"folder": "europe/austria/vienna", "ancestor-only": false},
                {"folder": "europe/germany", "ancestor-only": false},
            ],
            "remotes": [],
        }));
        let mut content = SelectionView::new();
        let menu = folder_menu(None, &catalog, &mut Default::default(), &mut content);

        let folder = |label: &str, route: &str| {
            MenuEntry::Item(
                MenuItem::new(label.to_owned())
                    .key(route.to_owned())
                    .icon_class("fa fa-fw fa-folder"),
            )
        };
        assert!(
            menu.children
                == [
                    folder("europe/austria/vienna", "folder:europe:austria:vienna"),
                    folder("europe/germany", "folder:europe:germany"),
                ]
        );
        let routes: Vec<_> = content.builders.keys().map(|key| key.to_string()).collect();
        assert_eq!(
            routes,
            ["folder:europe:austria:vienna", "folder:europe:germany"]
        );
    }

    #[test]
    fn no_folders_keeps_the_flat_remote_list() {
        let mut members = BTreeMap::from([(None, Menu::new().with_item(MenuItem::new("pve")))]);
        let menu = folder_menu(
            None,
            &FolderCatalog::default(),
            &mut members,
            &mut SelectionView::new(),
        );
        assert!(matches!(
            menu.children.as_slice(),
            [MenuEntry::Item(item)] if item.submenu.is_none()
        ));
    }

    #[test]
    fn equal_names_under_different_parents_keep_their_own_pages() {
        let catalog = test_catalog(json!({
            "folders": [
                {"folder": "vienna", "ancestor-only": false},
                {"folder": "vienna/test", "ancestor-only": false},
                {"folder": "berlin", "ancestor-only": false},
                {"folder": "berlin/test", "ancestor-only": false},
            ],
            "remotes": [],
        }));
        let mut content = SelectionView::new();
        let menu = folder_menu(None, &catalog, &mut Default::default(), &mut content);
        assert!(menu.children.iter().all(|entry| matches!(
            entry,
            MenuEntry::Item(item) if item.submenu.as_ref().is_some_and(|m| m.children.len() == 1)
        )));
        let routes: Vec<_> = content.builders.keys().map(|key| key.to_string()).collect();
        assert_eq!(
            routes,
            [
                "folder:berlin:test",
                "folder:berlin",
                "folder:vienna:test",
                "folder:vienna"
            ]
        );
        for route in &routes {
            let path = folder_route_path(route).unwrap();
            assert_eq!(catalog.folder(&path).unwrap().route(), *route);
        }
    }

    #[test]
    fn only_folder_routes_without_an_entry_get_a_status_entry() {
        let catalog = test_catalog(json!({
            "folders": [
                {"folder": "europe", "ancestor-only": true},
                {"folder": "europe/vienna", "ancestor-only": false},
            ],
            "remotes": [],
        }));
        let mut content = SelectionView::new();
        let mut entry = |route| unavailable_folder(route, &catalog, &mut content).is_some();
        assert!(entry("folder:europe"));
        assert!(entry("folder:unknown"));
        assert!(entry("folder:vienna"));
        assert!(!entry("folder:europe:vienna"));
        assert!(!entry("remote-vienna"));
    }
}

impl From<MainMenu> for VNode {
    fn from(val: MainMenu) -> Self {
        let comp = VComp::new::<PdmMainMenu>(Rc::new(val), None);
        VNode::from(comp)
    }
}
