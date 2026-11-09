use anyhow::Error;

use pwt::prelude::*;
use pwt::widget::InputPanel;
use pwt::widget::form::{Field, FormContext, InputType};

use proxmox_yew_comp::{EditWindow, SchemaValidation};

use pdm_api_types::PDM_PASSWORD_SCHEMA;

/// Check if the password of `userid` can be changed here.
///
/// Only the built-in 'pam' and 'pdm' realms store passwords, and other realms cannot use their
/// names.
pub(super) fn can_change_password(userid: &str) -> bool {
    matches!(userid.rsplit_once('@'), Some((_, "pam" | "pdm")))
}

/// Dialog for the logged-in user to change their own password.
pub(super) fn change_password_dialog(userid: String) -> EditWindow {
    let confirm_current = userid != "root@pam";

    EditWindow::new(tr!("Change Password"))
        .submit_text(tr!("Change Password"))
        .renderer(move |_: &FormContext| input_panel(confirm_current))
        .on_change(check_confirm_password)
        .on_submit(move |form_ctx: FormContext| change_password(userid.clone(), form_ctx))
}

fn input_panel(confirm_current: bool) -> Html {
    let mut panel = InputPanel::new().padding(4);

    if confirm_current {
        panel.add_field(
            tr!("Current Password"),
            Field::new()
                .name("confirmation-password")
                .required(true)
                .input_type(InputType::Password),
        );
    }

    panel
        .with_field(
            tr!("New Password"),
            Field::new()
                .name("password")
                .required(true)
                .schema(&PDM_PASSWORD_SCHEMA)
                .input_type(InputType::Password),
        )
        .with_field(
            tr!("Confirm New Password"),
            Field::new()
                .name("confirm-password")
                .required(true)
                .submit(false)
                .input_type(InputType::Password),
        )
        .into()
}

fn check_confirm_password(form_ctx: FormContext) {
    let password = form_ctx.read().get_field_text("password");
    let confirm = form_ctx.read().get_field_text("confirm-password");
    if !confirm.is_empty() {
        let valid = if password == confirm {
            Ok(confirm.into())
        } else {
            Err(tr!("Passwords do not match"))
        };
        form_ctx.write().set_field_valid("confirm-password", valid);
    }
}

async fn change_password(userid: String, form_ctx: FormContext) -> Result<(), Error> {
    let data = form_ctx.get_submit_data();
    let password = data["password"].as_str().unwrap_or_default();
    let confirmation_password = data["confirmation-password"].as_str();

    crate::pdm_client()
        .change_password(&userid, password, confirmation_password)
        .await
        .map_err(crate::shown_error)?;

    Ok(())
}
