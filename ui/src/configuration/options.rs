use std::rc::Rc;

use anyhow::Error;
use serde_json::Value;

use pwt::css::{FontStyle, Opacity};
use pwt::prelude::*;
use pwt::props::SubmitCallback;
use pwt::widget::form::{Field, Number};
use pwt::widget::{Container, InputPanel, Labelable};

use proxmox_schema::Schema;
use proxmox_yew_comp::form::delete_empty_values;
use proxmox_yew_comp::property_view::PropertyGrid;
use proxmox_yew_comp::{AclContext, EditableProperty, PropertyEditorState, SchemaValidation};

use pdm_api_types::{
    HTTP_PROXY_SCHEMA, METRIC_COLLECTION_INTERVAL_DEFAULT, METRIC_COLLECTION_INTERVAL_SCHEMA,
    PRIV_SYS_MODIFY, REMOTE_TASK_MAX_DAYS_DEFAULT, REMOTE_TASK_MAX_DAYS_SCHEMA,
    TASK_LOG_MAX_DAYS_SCHEMA,
};

const NODE_CONFIG_URL: &str = "/nodes/localhost/config";

/// The options of the Proxmox Datacenter Manager host from its node configuration.
#[function_component(OptionsPanel)]
pub fn options_panel() -> Html {
    let can_modify = use_context::<AclContext>()
        .is_some_and(|acl| acl.check_privs(&["system"], PRIV_SYS_MODIFY));

    PropertyGrid::new(PROPERTIES.with(Rc::clone))
        .class(pwt::css::FlexFit)
        .loader((
            |url: AttrValue| async move {
                proxmox_yew_comp::http_get_full(&*url, None)
                    .await
                    .map_err(crate::shown_error)
            },
            NODE_CONFIG_URL,
        ))
        .on_submit(can_modify.then(|| SubmitCallback::new(store_node_config)))
        .into()
}

async fn store_node_config(data: Value) -> Result<(), Error> {
    proxmox_yew_comp::http_put(NODE_CONFIG_URL, Some(data))
        .await
        .map_err(crate::shown_error)
}

thread_local! {
    static PROPERTIES: Rc<Vec<EditableProperty>> = Rc::new(vec![
        EditableProperty::new("http-proxy", tr!("HTTP Proxy"))
            .required(true)
            .placeholder(tr!("None"))
            .render_input_panel(|_| {
                input_panel(
                    tr!("HTTP Proxy"),
                    Field::new()
                        .name("http-proxy")
                        .schema(&HTTP_PROXY_SCHEMA)
                        .placeholder(tr!("None"))
                        .submit_empty(true),
                )
                .into()
            })
            .submit_hook(delete_if_empty("http-proxy")),
        EditableProperty::new("metric-collection-interval", tr!("Metric Collection Interval"))
            .required(true)
            .renderer(|_, value, _| {
                let seconds = |n| tr!("{n} second" | "{n} seconds" % n);
                match value.as_u64() {
                    Some(interval) => seconds(interval),
                    None => tr!("Default ({0})", seconds(METRIC_COLLECTION_INTERVAL_DEFAULT)),
                }
                .into()
            })
            .render_input_panel(|_| {
                number_input_panel(
                    tr!("Interval (seconds)"),
                    "metric-collection-interval",
                    &METRIC_COLLECTION_INTERVAL_SCHEMA,
                )
                .into()
            })
            .submit_hook(delete_if_empty("metric-collection-interval")),
        EditableProperty::new("remote-task-max-days", tr!("Remote Task Retention"))
            .required(true)
            .renderer(|_, value, _| match value.as_u64() {
                Some(days) => render_days(days),
                None => tr!("Default ({0})", render_days(REMOTE_TASK_MAX_DAYS_DEFAULT.into())),
            }
            .into())
            .render_input_panel(|_| {
                number_input_panel(
                    tr!("Retention (days)"),
                    "remote-task-max-days",
                    &REMOTE_TASK_MAX_DAYS_SCHEMA,
                )
                .with_large_custom_child(hint(tr!(
                    "The current day counts as one day, days start at 00:00 UTC. Lowering the \
                    value permanently removes older tasks within an hour."
                )))
                .into()
            })
            .submit_hook(delete_if_empty("remote-task-max-days")),
        EditableProperty::new("task-log-max-days", tr!("Task Archive Retention"))
            .required(true)
            .renderer(|_, value, _| match value.as_u64() {
                Some(days) => render_days(days),
                None => tr!("Default (limited by the number of archive files)"),
            }
            .into())
            .render_input_panel(|_| {
                number_input_panel(
                    tr!("Retention (days)"),
                    "task-log-max-days",
                    &TASK_LOG_MAX_DAYS_SCHEMA,
                )
                .with_large_custom_child(hint(tr!(
                    "Whole archive files are removed, so task logs may be kept longer. Lowering \
                    the value permanently removes older archives at midnight."
                )))
                .into()
            })
            .submit_hook(delete_if_empty("task-log-max-days")),
    ]);
}

fn render_days(days: u64) -> String {
    tr!("{n} day" | "{n} days" % days)
}

fn input_panel(label: String, field: impl Labelable) -> InputPanel {
    InputPanel::new()
        .class(pwt::css::FlexFit)
        .padding_x(2)
        .padding_y(1)
        .with_field(label, field)
}

fn number_input_panel(label: String, name: &str, schema: &'static Schema) -> InputPanel {
    input_panel(
        label,
        Number::<u64>::new()
            .name(name.to_string())
            .schema(schema)
            .submit_empty(true),
    )
}

fn hint(text: String) -> Container {
    Container::new()
        .class(FontStyle::TitleSmall)
        .class(Opacity::ThreeQuarters)
        .padding_top(2)
        // keep the dialog at the width of its fields, wrapping the text instead
        .style("max-width", "400px")
        .with_child(text)
}

/// Returns a submit hook that deletes the property instead of sending an empty value.
fn delete_if_empty(name: &'static str) -> impl Fn(PropertyEditorState) -> Result<Value, Error> {
    move |state: PropertyEditorState| {
        Ok(delete_empty_values(
            &state.get_submit_data(),
            &[name],
            false,
        ))
    }
}
