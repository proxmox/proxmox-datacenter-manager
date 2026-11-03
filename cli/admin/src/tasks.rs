use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

use anyhow::{Error, bail, format_err};
use serde_json::Value;

use proxmox_rest_server::TaskState;
use proxmox_router::RpcEnvironment;
use proxmox_router::cli::{
    CliCommand, CliCommandMap, ColumnConfig, CommandLineInterface, OUTPUT_FORMAT,
    default_table_format_options, format_and_print_result_full, get_output_format,
};
use proxmox_schema::api;

use pdm_api_types::{
    NODE_TASKS_LIST_TASKS_RETURN_TYPE, TaskFilters, UPID, strip_rfc3339_prefix_bytes,
};
use server::context::PdmApplication;

pub fn cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert("list", CliCommand::new(&API_METHOD_LIST_TASKS))
        .insert(
            "log",
            CliCommand::new(&API_METHOD_TASK_LOG).arg_param(&["upid"]),
        )
        .insert(
            "stop",
            CliCommand::new(&API_METHOD_STOP_TASK).arg_param(&["upid"]),
        )
        .into()
}

#[api(
    input: {
        properties: {
            filters: {
                type: TaskFilters,
                flatten: true,
            },
            "output-format": {
                schema: OUTPUT_FORMAT,
                optional: true,
            },
        },
    },
)]
/// List the tasks of the Proxmox Datacenter Manager.
fn list_tasks(
    filters: TaskFilters,
    param: Value,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    let output_format = get_output_format(&param);

    let tasks = server::api::nodes::tasks::list_tasks(filters, rpcenv, app)?;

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
        &NODE_TASKS_LIST_TASKS_RETURN_TYPE,
        &output_format,
        &options,
    );
    Ok(())
}

fn render_epoch(value: &Value, _record: &Value) -> Result<String, Error> {
    match value.as_i64() {
        Some(epoch) => proxmox_time::strftime_local("%c", epoch),
        None => Ok(String::new()),
    }
}

fn render_task_status(value: &Value, record: &Value) -> Result<String, Error> {
    let status = match value.as_str() {
        Some(status) => status,
        None if record["endtime"].is_null() => "running",
        None => "unknown",
    };
    Ok(status.to_string())
}

#[api(
    input: {
        properties: {
            upid: { type: UPID },
            follow: {
                type: bool,
                optional: true,
                default: false,
                description: "Follow the log until the task ends and fail if the task failed.",
            },
        },
    },
)]
/// Show the log of a task.
async fn task_log(upid: UPID, follow: bool) -> Result<(), Error> {
    let path = proxmox_rest_server::upid_log_path(&upid)?;
    let mut log = BufReader::new(
        File::open(path).map_err(|err| format_err!("unable to open task log - {err}"))?,
    );
    let mut stdout = std::io::stdout();
    let mut line = Vec::new();

    loop {
        // Check first, so that the log read afterwards is complete once the task ended.
        let active = follow && proxmox_rest_server::worker_is_active(&upid).await?;
        copy_log_lines(&mut log, &mut stdout, &mut line, !active)?;
        if !active {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    if !follow {
        return Ok(());
    }

    match proxmox_rest_server::upid_read_status(&upid)? {
        TaskState::OK { .. } | TaskState::Warning { .. } => Ok(()),
        TaskState::Error { message, .. } => bail!("task failed - {message}"),
        TaskState::Unknown { .. } => bail!("task ended with an unknown status"),
    }
}

/// Copy the complete lines of a task log without their time stamp. A partial last line is kept in
/// `line` for the next call, unless the task `ended`.
fn copy_log_lines(
    log: &mut impl BufRead,
    out: &mut impl Write,
    line: &mut Vec<u8>,
    ended: bool,
) -> Result<(), Error> {
    while log.read_until(b'\n', line)? > 0 {
        if !line.ends_with(b"\n") {
            break;
        }
        out.write_all(strip_rfc3339_prefix_bytes(line))?;
        line.clear();
    }

    if ended && !line.is_empty() {
        line.push(b'\n');
        out.write_all(strip_rfc3339_prefix_bytes(line))?;
        line.clear();
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            upid: { type: UPID },
        },
    },
)]
/// Try to stop a task.
async fn stop_task(upid: UPID) -> Result<(), Error> {
    if !proxmox_rest_server::worker_is_active(&upid).await? {
        bail!("task is not running");
    }
    proxmox_rest_server::abort_worker(upid).await
}

#[cfg(test)]
mod tests {
    use super::copy_log_lines;

    fn copy(mut log: &[u8], out: &mut Vec<u8>, line: &mut Vec<u8>, ended: bool) {
        copy_log_lines(&mut log, out, line, ended).unwrap();
    }

    #[test]
    fn copy_lines_of_running_task() {
        let (mut out, mut line) = (Vec::new(), Vec::new());

        copy(
            b"2026-11-16T02:46:24+00:00: first\nsec",
            &mut out,
            &mut line,
            false,
        );
        assert_eq!(out, b"first\n");
        assert_eq!(line, b"sec");

        copy(b"", &mut out, &mut line, false);
        copy(
            b"ond\nraw \xff\n2026-11-16T02:46:25+00:00: TASK O",
            &mut out,
            &mut line,
            false,
        );
        assert_eq!(out, b"first\nsecond\nraw \xff\n");

        copy(b"K", &mut out, &mut line, true);
        assert_eq!(out, b"first\nsecond\nraw \xff\nTASK OK\n");
        assert!(line.is_empty());
    }

    #[test]
    fn keep_lines_without_time_stamp() {
        let (mut out, mut line) = (Vec::new(), Vec::new());
        let log = b"Hit:1 http://deb.debian.org trixie\nnot a time stamp at all..: x\n";
        copy(log, &mut out, &mut line, true);
        assert_eq!(out, log);
    }
}
