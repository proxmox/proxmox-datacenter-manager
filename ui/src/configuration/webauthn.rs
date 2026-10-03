use std::rc::Rc;

use anyhow::Error;
use proxmox_client::ApiResponseData;
use pwt::css::ColorScheme;
use pwt::widget::Button;
use pwt::widget::Row;
use pwt::widget::form::Form;
use serde_json::Value;
use yew::prelude::Context as YewContext;
use yew::virtual_dom::VComp;
use yew::virtual_dom::VNode;

use pwt::prelude::*;
use pwt::widget::InputPanel;
use pwt::widget::form::{Checkbox, Field, FormContext, Hidden};

use proxmox_yew_comp::utils::render_boolean;
use proxmox_yew_comp::{ApiLoadCallback, ObjectGrid, ObjectGridRow, http_get_full};

const WEBAUTHN_CONFIG_URL: &str = "/config/access/tfa/webauthn";

#[function_component(WebauthnPanel)]
pub fn webauthn_panel() -> Html {
    ObjectGrid::new()
        .class(pwt::css::FlexFit)
        .editable(true)
        .loader(load_tfa_config())
        .on_submit(store_tfa_config)
        .rows(ROWS.with(Rc::clone))
        .into()
}

/// Loads the config with its digest as a property, which the editor submits as a hidden field, as
/// the object grid does not pass on the digest by itself.
fn load_tfa_config() -> ApiLoadCallback<Value> {
    ApiLoadCallback::new(|| async {
        let mut config: ApiResponseData<Value> = http_get_full(WEBAUTHN_CONFIG_URL, None).await?;
        if let Some(digest) = config.attribs.get("digest") {
            config.data["digest"] = digest.clone();
        }
        Ok(config)
    })
    .url(WEBAUTHN_CONFIG_URL)
}

async fn store_tfa_config(form: FormContext) -> Result<(), Error> {
    let data = form.get_submit_data();
    proxmox_yew_comp::http_put(WEBAUTHN_CONFIG_URL, Some(data)).await
}

thread_local! {
    static ROWS: Rc<Vec<ObjectGridRow>> = Rc::new(vec![
        ObjectGridRow::new("rp", tr!("Relying Party"))
            .editor(webauthn_config_editor)
            .placeholder(tr!("Not configured")),
        ObjectGridRow::new("origin", tr!("Origin"))
            .editor(webauthn_config_editor)
            .placeholder(tr!("Not configured")),
        ObjectGridRow::new("id", tr!("ID"))
            .editor(webauthn_config_editor)
            .placeholder(tr!("Not configured")),
        ObjectGridRow::new("allow-subdomains", tr!("Allow Subdomains"))
            .editor(webauthn_config_editor)
            .required(true)
            .renderer(|_name, value, record| {
                if record["rp"].is_null() {
                    tr!("Not configured").into()
                } else {
                    // allowed unless explicitly disabled
                    render_boolean(value.as_bool().unwrap_or(true)).into()
                }
            }),
    ]);
}

fn webauthn_config_editor(
    form_ctx: &FormContext,
    _name: &str,
    _value: &Value,
    _record: &Value,
) -> Html {
    WebauthnConfigEditor::new(form_ctx.clone()).into()
}

#[derive(PartialEq, Properties)]
pub struct WebauthnConfigEditor {
    form_ctx: FormContext,
}

impl WebauthnConfigEditor {
    pub fn new(form_ctx: FormContext) -> Self {
        yew::props!(Self { form_ctx })
    }
}

impl From<WebauthnConfigEditor> for VNode {
    fn from(val: WebauthnConfigEditor) -> Self {
        VComp::new::<PdmWebauthnConfigEditor>(Rc::new(val), None).into()
    }
}

pub struct PdmWebauthnConfigEditor {
    form_ctx: FormContext,
}

pub enum Msg {
    AutoFill,
}

impl Component for PdmWebauthnConfigEditor {
    type Message = Msg;
    type Properties = WebauthnConfigEditor;

    fn create(ctx: &YewContext<Self>) -> Self {
        Self {
            form_ctx: ctx.props().form_ctx.clone(),
        }
    }

    fn update(&mut self, _ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::AutoFill => {
                let location = web_sys::window()
                    .unwrap()
                    .document()
                    .unwrap()
                    .location()
                    .unwrap();
                let hostname = location.hostname().unwrap();
                let origin = location.origin().unwrap();
                let mut form = self.form_ctx.write();
                form.set_field_value("rp", hostname.clone().into());
                form.set_field_value("origin", origin.into());
                form.set_field_value("id", hostname.into());
                true
            }
        }
    }

    fn view(&self, ctx: &YewContext<Self>) -> Html {
        let panel = InputPanel::new()
            .padding(4)
            .with_field(
                tr!("Relying Party"),
                Field::new().name("rp").required(true).autofocus(true),
            )
            .with_field(tr!("Origin"), Field::new().name("origin").required(true))
            .with_field(tr!("ID"), Field::new().name("id").required(true))
            .with_field(
                tr!("Allow Subdomains"),
                Checkbox::new().name("allow-subdomains").default(true),
            )
            .with_custom_child(
                Row::new().with_flex_spacer().with_child(
                    Button::new(tr!("Auto-fill"))
                        .class(ColorScheme::Primary)
                        .icon_class("fa fa-fw fa-pencil-square-o")
                        .on_activate(ctx.link().callback(move |event: MouseEvent| {
                            event.stop_propagation();
                            Msg::AutoFill
                        })),
                ),
            );

        Form::new()
            .class(pwt::css::FlexFit)
            .form_context(self.form_ctx.clone())
            .with_child(panel)
            .with_child(Hidden::new().name("digest").submit_empty(false))
            .into()
    }
}
