//! Task commands and helpers for commands waiting for a task.

use std::fmt;
use std::time::Duration;

use anyhow::{Error, bail};
use serde::Serialize;
use serde_json::Value;

use proxmox_client::Client;
use proxmox_router::cli::{
    CliCommand, CliCommandMap, ColumnConfig, CommandLineInterface, OutputFormat,
    default_table_format_options, format_and_print_result, format_and_print_result_full,
};
use proxmox_schema::{ReturnType, api};

use pdm_api_types::remotes::REMOTE_ID_SCHEMA;
use pdm_api_types::{
    NODE_TASKS_LIST_TASKS_RETURN_TYPE, TaskFilters, TaskStateType, VIEW_ID_SCHEMA,
};
use pdm_client::PdmClient;

use crate::{client, env, time::render_epoch};

pub fn cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert("list", CliCommand::new(&API_METHOD_LIST_TASKS))
        .into()
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
                optional: true,
            },
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
            filters: {
                type: TaskFilters,
                flatten: true,
            },
        },
    },
)]
/// List the tasks of all remotes.
///
/// The list comes from the remote task cache. Tasks not started through the Proxmox Datacenter
/// Manager show up once the cache is refreshed, which happens every ten minutes.
async fn list_tasks(
    remote: Option<String>,
    view: Option<String>,
    filters: TaskFilters,
) -> Result<(), Error> {
    let tasks = client()?
        .list_remote_tasks(&filters, remote.as_deref(), view.as_deref())
        .await?;
    print_task_list(tasks, &NODE_TASKS_LIST_TASKS_RETURN_TYPE)
}

/// Print a task list, in text form as table of the start and end time, UPID and status.
pub fn print_task_list(tasks: impl Serialize, return_type: &ReturnType) -> Result<(), Error> {
    let options = default_table_format_options()
        .column(
            ColumnConfig::new("starttime")
                .right_align(false)
                .renderer(render_epoch),
        )
        .column(
            ColumnConfig::new("endtime")
                .right_align(false)
                .renderer(render_epoch),
        )
        .column(ColumnConfig::new("upid"))
        .column(ColumnConfig::new("status").renderer(render_task_status));

    format_and_print_result_full(
        &mut serde_json::to_value(tasks)?,
        return_type,
        &env().format_args.output_format.to_string(),
        &options,
    );
    Ok(())
}

fn render_task_status(value: &Value, record: &Value) -> Result<String, Error> {
    let status = match value.as_str() {
        Some(status) => status,
        None if record["endtime"].is_null() => "running",
        None => "unknown",
    };
    Ok(status.to_string())
}

/// Show the UPID of a task the command is going to wait for.
pub fn print_upid(upid: &impl fmt::Display) {
    if env().format_args.output_format == OutputFormat::Text {
        println!("upid: {upid}");
    } else {
        // keep stdout parseable, but show the UPID in case the wait is interrupted
        eprintln!("upid: {upid}");
    }
}

/// Print the status of an ended task and fail unless it finished OK or with warnings.
pub fn report_result(status: &impl Serialize, exitstatus: &str) -> Result<(), Error> {
    let output_format = env().format_args.output_format;
    if output_format != OutputFormat::Text {
        format_and_print_result(status, &output_format.to_string());
    }

    check_result(exitstatus)?;

    if output_format == OutputFormat::Text {
        println!("Task finished: {exitstatus}");
    }
    Ok(())
}

/// Fail unless a task finished OK or with warnings.
pub fn check_result(exitstatus: &str) -> Result<(), Error> {
    match TaskStateType::new_from_str(exitstatus) {
        TaskStateType::OK | TaskStateType::Warning => Ok(()),
        TaskStateType::Error => bail!("task failed - {exitstatus}"),
        TaskStateType::Unknown => bail!("task ended with an unknown status"),
    }
}

/// Wait for a PDM-local worker task while renewing the ticket, print its UPID and result, and
/// fail unless it finished OK or with warnings.
pub async fn wait_for_local(client: &PdmClient<Client>, upid: &str) -> Result<(), Error> {
    print_upid(&upid);
    let status = loop {
        crate::renew_ticket(client).await?;
        let status = client.local_task_status(upid).await?;
        if status["status"].as_str() != Some("running") {
            break status;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    report_result(&status, status["exitstatus"].as_str().unwrap_or("unknown"))
}
