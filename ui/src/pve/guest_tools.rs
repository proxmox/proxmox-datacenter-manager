//! The action buttons in the header of a guest panel.

use std::rc::Rc;

use yew::virtual_dom::{VComp, VNode};

use proxmox_yew_comp::{AclContext, TaskProgress};
use pwt::prelude::*;
use pwt::widget::menu::{MenuController, SplitButton};
use pwt::widget::{AlertDialog, Button, Tooltip};

use pdm_api_types::resource::{AsResourceView, PveResource};
use pdm_api_types::{PRIV_RESOURCE_MIGRATE, RemoteUpid};

use crate::renderer::render_resource_name;
use crate::widget::MigrateWindow;

use super::{
    ConfirmGuestAction, GuestInfo, PowerAction, PowerActionExt, blocked_reason, check_guest_privs,
    guest_status, shutdown_button_action, shutdown_menu, shutdown_menu_actions,
};

/// Start or Resume, Shutdown with the other power actions in its menu, and Migrate, like the
/// header of a guest in Proxmox VE. Templates get only Migrate.
#[derive(Clone, PartialEq, Properties)]
pub struct GuestTools {
    remote: AttrValue,
    /// The QEMU or LXC guest.
    guest: PveResource,
}

impl GuestTools {
    pub fn new(remote: impl Into<AttrValue>, guest: PveResource) -> Self {
        yew::props!(Self {
            remote: remote.into(),
            guest,
        })
    }
}

impl From<GuestTools> for VNode {
    fn from(val: GuestTools) -> Self {
        VComp::new::<PdmGuestTools>(Rc::new(val), None).into()
    }
}

#[derive(Clone, PartialEq)]
enum Dialog {
    Confirm(PowerAction),
    Migrate,
    Task(RemoteUpid),
    Error(String),
}

#[function_component(PdmGuestTools)]
fn guest_tools(props: &GuestTools) -> Html {
    let dialog = use_state(|| None::<Dialog>);
    // the split button reads its menu controller only when created
    let menu_controller = use_state(MenuController::new);
    let acl = use_context::<AclContext>();

    let guest = props.guest.as_resource_view();
    let (Some(vmid), Some(node), Some(guest_type), Some((_, template))) = (
        guest.vmid(),
        guest.node(),
        guest.guest_type(),
        guest_status(&guest),
    ) else {
        return html! {};
    };
    let guest_info = GuestInfo::new(guest_type.into(), vmid);
    let may = |privs| {
        acl.as_ref()
            .is_some_and(|acl| check_guest_privs(acl, &props.remote, vmid, privs))
    };
    let may_run = |action: PowerAction| may(action.privilege());
    let may_migrate = may(PRIV_RESOURCE_MIGRATE);

    let close = {
        let dialog = dialog.clone();
        Callback::from(move |_: ()| dialog.set(None))
    };
    let confirm = {
        let dialog = dialog.clone();
        Callback::from(move |action| dialog.set(Some(Dialog::Confirm(action))))
    };

    let power_buttons = (!template).then(|| {
        let start = PowerAction::start_or_resume(&guest);
        let start_button = start.button(&guest, may_run(start), {
            let confirm = confirm.clone();
            move |_| confirm.emit(start)
        });

        let may_shutdown = may_run(PowerAction::Shutdown);
        let shutdown_enabled = PowerAction::Shutdown.is_enabled(&guest, may_shutdown);
        let menu_enabled = shutdown_menu_actions(guest_info.guest_type)
            .iter()
            .any(|action| action.is_enabled(&guest, may_run(*action)));
        // the button runs the action it is labeled with, or else opens its menu
        let action = shutdown_button_action(&guest, may_run);
        let label = action.unwrap_or(PowerAction::Shutdown);
        let shutdown_button = SplitButton::new(label.label())
            .icon_class(label.icon_class())
            .menu_aria_label(tr!("More Power Actions"))
            .disabled(!shutdown_enabled && !menu_enabled)
            .menu_controller((*menu_controller).clone())
            .menu(shutdown_menu(&guest, may_run, confirm.clone()))
            .on_activate({
                let confirm = confirm.clone();
                let menu_controller = (*menu_controller).clone();
                move |_| match action {
                    Some(action) => confirm.emit(action),
                    None => menu_controller.open(),
                }
            });
        let shutdown_button: Html =
            match PowerAction::Shutdown.unavailable_reason(&guest, may_shutdown) {
                // a tooltip would cover the opened menu, so only a disabled button gets one
                Some(reason) if !shutdown_enabled && !menu_enabled => {
                    Tooltip::new(shutdown_button).tip(reason).into()
                }
                _ => shutdown_button.into(),
            };
        html! { <>{start_button}{shutdown_button}</> }
    });

    let migrate_blocked = blocked_reason((!may_migrate).then_some("Resource.Migrate"), None);
    let migrate_button = Button::new(tr!("Migrate"))
        .icon_class("fa fa-paper-plane-o")
        .disabled(migrate_blocked.is_some())
        .on_activate({
            let dialog = dialog.clone();
            move |_| dialog.set(Some(Dialog::Migrate))
        });
    let migrate_button: Html = match migrate_blocked {
        Some(reason) => Tooltip::new(migrate_button).tip(reason).into(),
        None => migrate_button.into(),
    };

    let dialog_view: Option<Html> = match (*dialog).clone() {
        None => None,
        Some(Dialog::Confirm(action)) => Some(
            ConfirmGuestAction::new(
                action,
                render_resource_name(&props.guest, false),
                props.remote.clone(),
                {
                    let dialog = dialog.clone();
                    let remote = props.remote.clone();
                    let node = node.to_string();
                    move |(action, overrule_shutdown): (PowerAction, bool)| {
                        let dialog = dialog.clone();
                        let remote = remote.clone();
                        let node = node.clone();
                        wasm_bindgen_futures::spawn_local(async move {
                            match action
                                .run(&remote, &node, guest_info, overrule_shutdown)
                                .await
                            {
                                Ok(upid) => dialog.set(Some(Dialog::Task(upid))),
                                Err(err) => {
                                    dialog.set(Some(Dialog::Error(crate::error_text(&err))))
                                }
                            }
                        });
                    }
                },
                close.clone(),
            )
            .can_overrule_shutdown(PowerAction::can_overrule_shutdown(&guest))
            .into(),
        ),
        Some(Dialog::Migrate) => Some(
            MigrateWindow::new(props.remote.clone(), guest_info, guest.name().to_string())
                .source_node(AttrValue::from(node.to_string()))
                .on_close(close.clone())
                .on_submit({
                    let dialog = dialog.clone();
                    move |upid| dialog.set(Some(Dialog::Task(upid)))
                })
                .into(),
        ),
        Some(Dialog::Task(upid)) => Some(
            TaskProgress::new(upid.to_string())
                .base_url(format!("/pve/remotes/{}/tasks", upid.remote()))
                .on_close(close.clone())
                .into(),
        ),
        Some(Dialog::Error(message)) => Some(
            AlertDialog::new(message)
                .title(tr!("Error"))
                .on_close(close.clone())
                .into(),
        ),
    };

    html! {
        <>
            {power_buttons}
            {migrate_button}
            {dialog_view}
        </>
    }
}
