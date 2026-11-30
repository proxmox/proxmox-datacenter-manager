use std::rc::Rc;

use html::IntoPropValue;
use yew::virtual_dom::{Key, VComp, VNode};

use pwt::css::{self, Display, FlexFit};
use pwt::prelude::*;
use pwt::state::{NavigationContextExt, Selection};
use pwt::widget::nav::{Menu, MenuItem, NavigationDrawer};
use pwt::widget::{Container, Panel, Row, SelectionView, SelectionViewRenderInfo};

use proxmox_yew_comp::{AclContext, NotesView, XTermJs};

use pdm_api_types::remotes::RemoteType;
use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_SYS_AUDIT, PRIV_SYS_CONSOLE, PRIV_SYS_MODIFY};

use crate::ceph::CephView;
use crate::configuration::subscription_panel::SubscriptionPanel;
use crate::configuration::subscription_registry::SubscriptionRegistryProps;
use crate::configuration::views::ViewGrid;
use crate::dashboard::view::View;
use crate::guests::GuestPanel;
use crate::remotes::{DisabledRemote, RemotesPanel};
use crate::sdn::ZoneTree;
use crate::sdn::evpn::EvpnPanel;
use crate::{
    AccessControl, CertificatesPanel, RemoteListCacheEntry, ServerAdministration,
    SystemConfiguration,
};

use pwt_macros::builder;

#[derive(Clone, PartialEq, Properties)]
#[builder]
pub struct MainMenu {
    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    pub username: Option<AttrValue>,

    /// If set, add a loading indicator to the remote menu.
    ///
    /// Just to indicate that the remote list may not be up to date.
    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    pub remote_list_loading: bool,

    /// Set the list of remotes
    #[builder]
    #[prop_or_default]
    pub remote_list: Vec<RemoteListCacheEntry>,

    #[builder]
    #[prop_or_default]
    pub view_list: Vec<String>,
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
    icon_class: Option<&'static str>,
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
    text: impl Into<String>,
    id: &str,
    icon_class: Option<&'static str>,
    renderer: impl 'static + Fn(&SelectionViewRenderInfo) -> Html,
    submenu: Menu,
) {
    view.add_builder(id, renderer);
    let mut item = MenuItem::new(text.into())
        .key(id.to_string())
        .icon_class(icon_class);
    // an empty submenu would still show an expander
    if !submenu.children.is_empty() {
        item.set_submenu(submenu);
    }
    menu.add_item(item);
}

impl PdmMainMenu {}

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

        for view in &props.view_list {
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
            tr!("Views"),
            "views",
            Some("fa fa-th-large"),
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
                    let mut notes = NotesView::new((
                        |url: AttrValue| async move {
                            proxmox_yew_comp::http_get_full(&*url, None)
                                .await
                                .map_err(crate::shown_error)
                        },
                        "/config/notes",
                    ));

                    if allow_editing {
                        notes.set_on_submit(|notes| async move {
                            proxmox_yew_comp::http_put(
                                "/config/notes",
                                Some(serde_json::to_value(&notes)?),
                            )
                            .await
                            .map_err(crate::shown_error)
                        });
                    }

                    Container::new()
                        .class("pwt-content-spacer")
                        .class(pwt::css::FlexFit)
                        .with_child(notes)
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
            tr!("Configuration"),
            "configuration",
            Some("fa fa-gears"),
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
            tr!("Administration"),
            "administration",
            Some("fa fa-wrench"),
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
                tr!("SDN"),
                "sdn",
                Some("fa fa-sdn"),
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

        let mut remote_submenu = Menu::new();

        for remote in props.remote_list.iter() {
            register_view(
                &mut remote_submenu,
                &mut content,
                &remote.id,
                &format!("remote-{}", remote.id),
                Some(if remote.disabled {
                    "fa fa-ban"
                } else {
                    "fa fa-server"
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

        register_submenu(
            &mut menu,
            &mut content,
            tr!("Remotes"),
            "remotes",
            Some(if props.remote_list_loading {
                "fa fa-refresh fa-spin"
            } else {
                "fa fa-server"
            }),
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

impl From<MainMenu> for VNode {
    fn from(val: MainMenu) -> Self {
        let comp = VComp::new::<PdmMainMenu>(Rc::new(val), None);
        VNode::from(comp)
    }
}
