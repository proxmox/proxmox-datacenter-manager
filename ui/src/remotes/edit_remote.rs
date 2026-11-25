use std::rc::Rc;

use serde_json::Value;
use yew::html::IntoEventCallback;
use yew::virtual_dom::{VComp, VNode};

use pwt::css::FlexFit;
use pwt::prelude::*;
use pwt::widget::form::{Checkbox, DisplayField, Field, FormContext, InputType};
use pwt::widget::{Container, InputPanel};

use crate::folders::{FolderCatalog, Placement, PlacementField};
use proxmox_yew_comp::AclContext;
use proxmox_yew_comp::percent_encoding::percent_encode_component;
use proxmox_yew_comp::{EditWindow, SchemaValidation};

use proxmox_schema::ApiType;

use super::NodeUrlList;

use pwt_macros::builder;

#[derive(PartialEq, Properties)]
#[builder]
pub struct EditRemote {
    remote_id: String,
    /// Done callback, called after Close, Abort or Submit.
    #[builder_cb(IntoEventCallback, into_event_callback, ())]
    #[prop_or_default]
    pub on_done: Option<Callback<()>>,
}

impl EditRemote {
    pub fn new(remote_id: &str) -> Self {
        yew::props!(Self {
            remote_id: remote_id.to_owned()
        })
    }
}

#[function_component(PdmEditRemote)]
fn pdm_edit_remote(props: &EditRemote) -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    let acl = use_context::<AclContext>().expect("no ACL context");
    // the editor shows the home folder only to who may file the remote
    let may_file = acl.check_privs(&["access", "acl"], pdm_api_types::PRIV_ACCESS_MODIFY);
    let home = Placement::RemoteHome
        .field(&catalog, &acl)
        .object(&props.remote_id);
    let url = format!(
        "/remotes/remote/{}/config",
        percent_encode_component(&props.remote_id)
    );
    let for_load = home.clone();
    let for_submit = home.clone();
    EditWindow::new(tr!("Edit") + ": " + &tr!("Remote"))
        .width(800)
        .min_height(400)
        .on_done(props.on_done.clone())
        .loader((move |url| for_load.clone().load(url), url))
        .renderer({
            let remote_id = props.remote_id.clone();
            move |form_ctx| edit_remote_input_panel(form_ctx, &remote_id, may_file.then_some(&home))
        })
        .on_submit({
            let url = format!(
                "/remotes/remote/{}",
                percent_encode_component(&props.remote_id)
            );
            move |form_ctx: FormContext| {
                let url = url.clone();
                let home = for_submit.clone();
                let catalog = catalog.clone();
                async move {
                    let mut data = form_ctx.get_submit_data();
                    if data["disable"] == Value::Bool(false) {
                        data["disable"] = Value::Null;
                    }
                    let data = home.update(&form_ctx, data, &["web-url", "disable"])?;

                    if let Err(err) = proxmox_yew_comp::http_put::<()>(&url, Some(data)).await {
                        home.reload_review(&form_ctx, &err);
                        return Err(crate::shown_error(err));
                    }
                    catalog.refresh();
                    Ok(())
                }
            }
        })
        .into()
}

fn edit_remote_input_panel(
    form: &FormContext,
    remote_id: &str,
    home: Option<&PlacementField>,
) -> Html {
    // fixed labels, so that the fields stay in place when the review of a move adds its rows
    let mut panel = InputPanel::new()
        .class(FlexFit)
        .padding(4)
        .width("auto")
        .label_width("10rem")
        .field_width("minmax(0, 1fr)")
        .with_field(
            tr!("Remote ID"),
            DisplayField::new()
                .value(remote_id.to_string())
                .key("remote-id"),
        )
        .with_field(
            tr!("User/Token"),
            Field::new()
                .name("authid")
                .schema(&pdm_api_types::Authid::API_SCHEMA)
                .required(true),
        )
        .with_field(
            tr!("Password/Secret"),
            Field::new()
                .name("token")
                .placeholder(tr!("Unchanged"))
                .input_type(InputType::Password)
                .required(false),
        )
        .with_field(
            tr!("Web UI URL"),
            Field::new()
                .name("web-url")
                .placeholder(tr!("Use first endpoint.")),
        )
        .with_field(
            tr!("Enable"),
            Checkbox::new()
                .name("disable")
                .default(true)
                .submit_on_value(false)
                .submit_off_value(true),
        );
    if let Some(home) = home {
        home.add_to(&mut panel, form);
    }
    panel.add_custom_child(
        Container::new()
            .key("nodes-title")
            .padding_top(4)
            .class("pwt-font-title-medium")
            .with_child(tr!("Endpoints")),
    );
    panel.add_custom_child(NodeUrlList::new().name("nodes").key("nodes").padding_top(2));
    if let Some(home) = home {
        home.add_review_to(&mut panel, form);
    }
    panel.into()
}

impl From<EditRemote> for VNode {
    fn from(val: EditRemote) -> Self {
        let comp = VComp::new::<PdmEditRemote>(Rc::new(val), None);
        VNode::from(comp)
    }
}
