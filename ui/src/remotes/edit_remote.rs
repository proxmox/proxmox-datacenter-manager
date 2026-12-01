use std::rc::Rc;

use anyhow::Error;
use serde_json::Value;
use yew::html::IntoEventCallback;
use yew::virtual_dom::{VComp, VNode};

use pwt::css::FlexFit;
use pwt::prelude::*;
use pwt::widget::form::{Checkbox, DisplayField, Field, FormContext, InputType};
use pwt::widget::{Container, InputPanel};

use crate::folders::FolderCatalog;
use proxmox_client::ApiResponseData;
use proxmox_yew_comp::form::delete_empty_values;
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

async fn load_remote(url: AttrValue) -> Result<ApiResponseData<Value>, Error> {
    proxmox_yew_comp::http_get_full(&*url, None)
        .await
        .map_err(crate::shown_error)
}

#[function_component(PdmEditRemote)]
fn pdm_edit_remote(props: &EditRemote) -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    let url = format!(
        "/remotes/remote/{}/config",
        percent_encode_component(&props.remote_id)
    );
    EditWindow::new(tr!("Edit") + ": " + &tr!("Remote"))
        .width(800)
        .min_height(400)
        .on_done(props.on_done.clone())
        .loader((load_remote, url))
        .renderer({
            let remote_id = props.remote_id.clone();
            move |_| edit_remote_input_panel(&remote_id)
        })
        .on_submit({
            let url = format!(
                "/remotes/remote/{}",
                percent_encode_component(&props.remote_id)
            );
            move |form_ctx: FormContext| {
                let url = url.clone();
                let catalog = catalog.clone();
                async move {
                    let mut data = form_ctx.get_submit_data();
                    if data["disable"] == Value::Bool(false) {
                        data["disable"] = Value::Null;
                    }
                    let data = delete_empty_values(&data, &["web-url", "disable"], true);

                    proxmox_yew_comp::http_put::<()>(&url, Some(data))
                        .await
                        .map_err(crate::shown_error)?;
                    // the catalog also holds whether a remote is disabled
                    catalog.refresh();
                    Ok(())
                }
            }
        })
        .into()
}

fn edit_remote_input_panel(remote_id: &str) -> Html {
    InputPanel::new()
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
        )
        .with_custom_child(
            Container::new()
                .key("nodes-title")
                .padding_top(4)
                .class("pwt-font-title-medium")
                .with_child(tr!("Endpoints")),
        )
        .with_custom_child(NodeUrlList::new().name("nodes").key("nodes").padding_top(2))
        .into()
}

impl From<EditRemote> for VNode {
    fn from(val: EditRemote) -> Self {
        let comp = VComp::new::<PdmEditRemote>(Rc::new(val), None);
        VNode::from(comp)
    }
}
