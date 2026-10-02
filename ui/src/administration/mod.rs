use std::rc::Rc;

use html::IntoPropValue;
use pwt::prelude::*;
use pwt::props::StorageLocation;
use yew::virtual_dom::{VComp, VNode};

use pwt::state::NavigationContainer;
use pwt::widget::{Column, Container, MiniScrollMode, Row, TabBarItem, TabPanel};

use pwt_macros::builder;

//mod server_status;
//pub use server_status::ServerStatus;

//mod services;
//pub use services::Services;

mod node_status;

use node_status::PackageVersionsButton;

use proxmox_yew_comp::{
    AccessLog, AclContext, AptHistory, AptPackageManager, AptRepositories, ExistingProduct, Syslog,
    Tasks,
};

use pdm_api_types::{PRIV_SYS_AUDIT, PRIV_SYS_MODIFY};

use crate::pdm_subscription_title_and_message;

#[derive(Clone, PartialEq, Properties)]
#[builder]
pub struct ServerAdministration {
    #[builder(IntoPropValue, into_prop_value)]
    #[prop_or_default]
    pub username: Option<AttrValue>,

    /// Whether the user may audit the system log, which includes the terminal output of past APT
    /// transactions.
    #[builder]
    #[prop_or_default]
    pub audit_system_log: bool,
}

impl ServerAdministration {
    pub fn new() -> Self {
        yew::props!(Self {})
    }
}

pub enum Msg {
    UpdateAcl(AclContext),
}

pub struct PdmServerAdministration {
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
}

impl Component for PdmServerAdministration {
    type Message = Msg;
    type Properties = ServerAdministration;

    fn create(ctx: &Context<Self>) -> Self {
        let (acl_context, _acl_context_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .expect("acl context not present");

        Self {
            acl_context,
            _acl_context_handle,
        }
    }

    fn update(&mut self, _ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::UpdateAcl(acl_context) => {
                self.acl_context = acl_context;
                true
            }
        }
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        // The upgrade shell runs as root without a login, the server only allows that for root@pam
        let enable_upgrade = ctx.props().username.as_deref() == Some("root@pam");
        let enable_term_log = ctx.props().audit_system_log;

        let mut panel = TabPanel::new()
            .state_id(StorageLocation::session("ServerAdministrationState"))
            .class(pwt::css::FlexFit)
            //.title("Server Administration")
            .router(true)
            .scroll_mode(MiniScrollMode::Arrow);
        /*
        .with_item_builder(
            TabBarItem::new()
                .key("server-status")
                .label("Server status")
                .icon_class("fa fa-area-chart"),
            |_| html! { <ServerStatus/> },
        )
        .with_item_builder(
            TabBarItem::new()
                .key("service")
                .label("Services")
                .icon_class("fa fa-gears"),
            |_| Services::new().into(),
        )
        */

        let may_audit_status = self
            .acl_context
            .check_privs(&["system", "status"], PRIV_SYS_AUDIT);
        if may_audit_status {
            panel.add_item_builder(
                TabBarItem::new()
                    .key("status")
                    .label(tr!("Node Status"))
                    .icon_class("fa fa-book"),
                move |_| node_status::NodeStatus::new().into(),
            );
        }

        // the package, repository and update history API is checked on the root path
        if self.acl_context.check_privs(&[], PRIV_SYS_AUDIT) {
            // the changelogs of the pending updates need System.Modify, as they are downloaded
            let show_update_changelogs = self.acl_context.check_privs(&[], PRIV_SYS_MODIFY);
            panel.add_item_builder(
                TabBarItem::new()
                    .key("updates")
                    .label(tr!("Updates"))
                    .icon_class("fa fa-refresh"),
                move |_| {
                    Column::new()
                        .class("pwt-content-spacer")
                        .class(pwt::css::FlexFit)
                        .gap(2)
                        .with_optional_child(
                            (!may_audit_status)
                                .then(|| Row::new().with_child(html! { <PackageVersionsButton/> })),
                        )
                        .with_child(
                            AptPackageManager::new()
                                .enable_upgrade(enable_upgrade)
                                .show_update_changelogs(show_update_changelogs)
                                .subscription_url("/nodes/localhost/subscription")
                                .subscription_message(pdm_subscription_title_and_message()),
                        )
                        .into()
                },
            );
            panel.add_item_builder(
                TabBarItem::new()
                    .key("repositories")
                    .label(tr!("Repositories"))
                    .icon_class("fa fa-files-o"),
                |_| {
                    Container::new()
                        .class("pwt-content-spacer")
                        .class(pwt::css::FlexFit)
                        .with_child(AptRepositories::new().product(ExistingProduct::PDM))
                        .into()
                },
            );
            panel.add_item_builder(
                TabBarItem::new()
                    .key("update-history")
                    .label(tr!("Update History"))
                    .icon_class("fa fa-history"),
                move |_| {
                    Container::new()
                        .class("pwt-content-spacer")
                        .class(pwt::css::FlexFit)
                        .with_child(AptHistory::new().enable_term_log(enable_term_log))
                        .into()
                },
            );
        }

        if self
            .acl_context
            .check_privs(&["system", "log"], PRIV_SYS_AUDIT)
        {
            panel.add_item_builder(
                TabBarItem::new()
                    .key("syslog")
                    .label(tr!("System Log"))
                    .icon_class("fa fa-list"),
                |_| {
                    Container::new()
                        .class("pwt-content-spacer")
                        .class(pwt::css::FlexFit)
                        .with_child(Syslog::new().structured(true))
                        .into()
                },
            );
            panel.add_item_builder(
                TabBarItem::new()
                    .key("access-log")
                    .label(tr!("Access Log"))
                    .icon_class("fa fa-history"),
                |_| {
                    Container::new()
                        .class("pwt-content-spacer")
                        .class(pwt::css::FlexFit)
                        .with_child(AccessLog::new())
                        .into()
                },
            );
        }

        // users can always see their own tasks
        panel.add_item_builder(
            TabBarItem::new()
                .key("tasks")
                .label(tr!("Tasks"))
                .icon_class("fa fa-list-alt"),
            |_| {
                Container::new()
                    .class("pwt-content-spacer")
                    .class(pwt::css::FlexFit)
                    .with_child(Tasks::new())
                    .into()
            },
        );

        NavigationContainer::new().with_child(panel).into()
    }
}

impl From<ServerAdministration> for VNode {
    fn from(val: ServerAdministration) -> Self {
        let comp = VComp::new::<PdmServerAdministration>(Rc::new(val), None);
        VNode::from(comp)
    }
}
