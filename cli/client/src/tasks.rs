//! Task commands and helpers for commands waiting for a task.

use std::fmt;
use std::io::Write;
use std::time::Duration;

use anyhow::{Error, bail};
use serde::Serialize;
use serde_json::Value;

use proxmox_client::Client;
use proxmox_router::cli::{
    CliCommand, CliCommandMap, ColumnConfig, CommandLineInterface, OutputFormat,
    default_table_format_options, format_and_print_result, format_and_print_result_full,
};
use proxmox_schema::{ApiType, ReturnType, Schema, StringSchema, api};

use pdm_api_types::folders::FOLDER_PATH_SCHEMA;
use pdm_api_types::remotes::{REMOTE_ID_SCHEMA, RemoteType};
use pdm_api_types::{
    NODE_SCHEMA, NODE_TASKS_LIST_TASKS_RETURN_TYPE, REMOTE_TASK_VMID_SCHEMA, RemoteUpid,
    TaskFilters, TaskStateType, VIEW_ID_SCHEMA, strip_rfc3339_prefix,
};
use pdm_client::PdmClient;
use pdm_client::types::TaskLogLine;

use crate::upid::parse_for_remote;
use crate::{client, env, time::render_epoch};

/// UPID argument of the commands for the tasks of a single remote.
const UPID_ARG_SCHEMA: Schema =
    StringSchema::new("The task UPID, optionally with the remote name prefix").schema();

/// UPID argument of the commands for the tasks of all remotes.
const REMOTE_UPID_ARG_SCHEMA: Schema =
    StringSchema::new("The task UPID with the remote name prefix, as 'task list' shows it.")
        .schema();

pub fn cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert("list", CliCommand::new(&API_METHOD_LIST_TASKS))
        .insert(
            "log",
            CliCommand::new(&API_METHOD_TASK_LOG).arg_param(&["upid"]),
        )
        .insert(
            "status",
            CliCommand::new(&API_METHOD_TASK_STATUS).arg_param(&["upid"]),
        )
        .insert(
            "stop",
            CliCommand::new(&API_METHOD_STOP_TASK).arg_param(&["upid"]),
        )
        .into()
}

/// The task commands of a remote type, which take the remote before the UPID.
pub fn remote_cli(list: CliCommand) -> CommandLineInterface {
    CliCommandMap::new()
        .insert("list", list)
        .insert(
            "log",
            CliCommand::new(&API_METHOD_REMOTE_TASK_LOG).arg_param(&["remote", "upid"]),
        )
        .insert(
            "status",
            CliCommand::new(&API_METHOD_REMOTE_TASK_STATUS).arg_param(&["remote", "upid"]),
        )
        .insert(
            "stop",
            CliCommand::new(&API_METHOD_REMOTE_STOP_TASK).arg_param(&["remote", "upid"]),
        )
        .into()
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
                optional: true,
            },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: {
                schema: REMOTE_TASK_VMID_SCHEMA,
                optional: true,
            },
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
            folder: {
                schema: FOLDER_PATH_SCHEMA,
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
/// Manager show up once the cache is refreshed, which happens every ten minutes. With `--node`,
/// only the tasks that ran on a node with that name are listed, with `--vmid` and `--remote` only
/// the tasks of the guest with that ID.
async fn list_tasks(
    remote: Option<String>,
    node: Option<String>,
    vmid: Option<u32>,
    view: Option<String>,
    folder: Option<String>,
    filters: TaskFilters,
) -> Result<(), Error> {
    if vmid.is_some() && remote.is_none() {
        bail!("--vmid requires --remote, as guest IDs are unique only within a remote");
    }
    let tasks = client()?
        .list_remote_tasks(
            &filters,
            remote.as_deref(),
            node.as_deref(),
            vmid,
            view.as_deref(),
            folder.as_deref(),
        )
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

#[api(
    input: {
        properties: {
            upid: { schema: REMOTE_UPID_ARG_SCHEMA },
        }
    }
)]
/// Query the status of a remote task.
async fn task_status(upid: String) -> Result<(), Error> {
    print_status(&parse_for_remote(None, &upid)?).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            upid: { schema: UPID_ARG_SCHEMA },
        }
    }
)]
/// Query the status of a task.
async fn remote_task_status(remote: String, upid: String) -> Result<(), Error> {
    print_status(&parse_for_remote(Some(&remote), &upid)?).await
}

async fn print_status(upid: &RemoteUpid) -> Result<(), Error> {
    let client = client()?;
    let (mut status, schema) = match upid.remote_type() {
        RemoteType::Pve => (
            serde_json::to_value(client.pve_task_status(upid).await?)?,
            &pve_api_types::TaskStatus::API_SCHEMA,
        ),
        RemoteType::Pbs => (
            serde_json::to_value(client.pbs_task_status(upid).await?)?,
            &pdm_api_types::pbs::TaskStatus::API_SCHEMA,
        ),
    };

    format_and_print_result_full(
        &mut status,
        &ReturnType::new(false, schema),
        &env().format_args.output_format.to_string(),
        &Default::default(),
    );
    Ok(())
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

const LOG_LINES_PER_REQUEST: u64 = 500;

/// Interval for checking a followed task for new log lines and its end.
const LOG_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[api(
    input: {
        properties: {
            upid: { schema: REMOTE_UPID_ARG_SCHEMA },
            follow: {
                type: bool,
                optional: true,
                default: false,
                description: "Follow the log until the task ends and fail if the task failed.",
            },
        }
    }
)]
/// Show the log of a remote task.
async fn task_log(upid: String, follow: bool) -> Result<(), Error> {
    print_log(&parse_for_remote(None, &upid)?, follow).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            upid: { schema: UPID_ARG_SCHEMA },
            follow: {
                type: bool,
                optional: true,
                default: false,
                description: "Follow the log until the task ends and fail if the task failed.",
            },
        }
    }
)]
/// Show the log of a task.
async fn remote_task_log(remote: String, upid: String, follow: bool) -> Result<(), Error> {
    print_log(&parse_for_remote(Some(&remote), &upid)?, follow).await
}

#[api(
    input: {
        properties: {
            upid: { schema: REMOTE_UPID_ARG_SCHEMA },
        }
    }
)]
/// Try to stop a remote task.
async fn stop_task(upid: String) -> Result<(), Error> {
    stop(&parse_for_remote(None, &upid)?).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            upid: { schema: UPID_ARG_SCHEMA },
        }
    }
)]
/// Try to stop a task.
async fn remote_stop_task(remote: String, upid: String) -> Result<(), Error> {
    stop(&parse_for_remote(Some(&remote), &upid)?).await
}

async fn stop(upid: &RemoteUpid) -> Result<(), Error> {
    let client = client()?;
    match upid.remote_type() {
        RemoteType::Pve => client.pve_stop_task(upid).await?,
        RemoteType::Pbs => client.pbs_stop_task(upid).await?,
    }
    Ok(())
}

async fn print_log(upid: &RemoteUpid, follow: bool) -> Result<(), Error> {
    let client = client()?;
    let task = RemoteTask {
        client: &client,
        upid,
    };
    // as the command-line tools of Proxmox Backup Server do
    let strip_time_stamps = upid.remote_type() == RemoteType::Pbs;
    let mut out = std::io::stdout();

    if follow {
        follow_log(&task, &mut out, strip_time_stamps, LOG_POLL_INTERVAL).await
    } else {
        print_log_lines(&task, &mut out, 0, false, strip_time_stamps).await?;
        Ok(())
    }
}

/// The log and status of a task, separate from the client so that following a log can be tested.
trait TaskLog {
    /// Read up to `limit` log lines from line `start` on, as the remote counts it.
    async fn read(&self, start: u64, limit: u64) -> Result<Vec<TaskLogLine>, Error>;

    /// Return the exit status of the task, or `None` while it is running.
    async fn exit_status(&self) -> Result<Option<String>, Error>;
}

struct RemoteTask<'a> {
    client: &'a PdmClient<Client>,
    upid: &'a RemoteUpid,
}

impl TaskLog for RemoteTask<'_> {
    async fn read(&self, start: u64, limit: u64) -> Result<Vec<TaskLogLine>, Error> {
        let (start, limit) = (Some(start), Some(limit));
        Ok(match self.upid.remote_type() {
            RemoteType::Pve => self.client.pve_task_log(self.upid, start, limit).await?,
            RemoteType::Pbs => self.client.pbs_task_log(self.upid, start, limit).await?,
        })
    }

    async fn exit_status(&self) -> Result<Option<String>, Error> {
        // This is queried once per poll, and following a log can take longer than a ticket is
        // valid.
        crate::renew_ticket(self.client).await?;

        let (running, exitstatus) = match self.upid.remote_type() {
            RemoteType::Pve => {
                let status = self.client.pve_task_status(self.upid).await?;
                (status.is_running(), status.exitstatus)
            }
            RemoteType::Pbs => {
                let status = self.client.pbs_task_status(self.upid).await?;
                (status.is_running(), status.exitstatus)
            }
        };
        Ok((!running).then(|| exitstatus.unwrap_or_default()))
    }
}

/// Print new log lines until the task ended and fail unless it finished OK or with warnings.
async fn follow_log(
    task: &impl TaskLog,
    out: &mut impl Write,
    strip_time_stamps: bool,
    poll_interval: Duration,
) -> Result<(), Error> {
    let mut printed = 0;
    loop {
        // Query the status first, so that the log read afterwards is complete once the task ended.
        let exitstatus = task.exit_status().await?;
        let running = exitstatus.is_none();
        printed = print_log_lines(task, out, printed, running, strip_time_stamps).await?;
        if let Some(exitstatus) = exitstatus {
            return check_result(&exitstatus);
        }
        tokio::time::sleep(poll_interval).await;
    }
}

/// Print the log lines after line number `printed` and return the number of the last line.
async fn print_log_lines(
    task: &impl TaskLog,
    out: &mut impl Write,
    mut printed: i64,
    running: bool,
    strip_time_stamps: bool,
) -> Result<i64, Error> {
    loop {
        let mut lines = task.read(printed as u64, LOG_LINES_PER_REQUEST).await?;
        let count = lines.len() as u64;

        // Proxmox VE returns this placeholder line for an empty log.
        if running && printed == 0 && count == 1 && lines[0].t == "no content" {
            lines.clear();
        }

        for line in lines {
            // Proxmox Backup Server starts with the line at `start`, which was printed already.
            if line.n > printed {
                let text = match strip_time_stamps {
                    true => strip_rfc3339_prefix(&line.t),
                    false => &line.t,
                };
                writeln!(out, "{text}")?;
                printed = line.n;
            }
        }

        if count < LOG_LINES_PER_REQUEST {
            return Ok(printed);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use anyhow::Error;

    use pdm_client::types::TaskLogLine;

    use super::{TaskLog, follow_log, print_log_lines};

    /// A task whose log grows with every status query and that ends with the last query.
    struct FakeTask {
        /// Whether `start` is the first line returned, as on Proxmox Backup Server, instead of the
        /// number of lines to skip, as on Proxmox VE.
        pbs: bool,
        /// The number of log lines after each status query.
        lines_per_query: Vec<usize>,
        exitstatus: &'static str,
        queries: Mutex<usize>,
    }

    impl FakeTask {
        fn new(pbs: bool, lines_per_query: &[usize], exitstatus: &'static str) -> Self {
            Self {
                pbs,
                lines_per_query: lines_per_query.to_vec(),
                exitstatus,
                queries: Mutex::new(0),
            }
        }
    }

    impl TaskLog for FakeTask {
        async fn read(&self, start: u64, limit: u64) -> Result<Vec<TaskLogLine>, Error> {
            let queries = *self.queries.lock().unwrap();
            let total = match queries {
                0 => *self.lines_per_query.last().unwrap(),
                n => self.lines_per_query[n - 1],
            };
            if total == 0 && !self.pbs {
                return Ok(vec![TaskLogLine {
                    n: 1,
                    t: "no content".to_string(),
                }]);
            }

            let first = match self.pbs {
                true => start.max(1),
                false => start + 1,
            };
            Ok((first..=total as u64)
                .take(limit as usize)
                .map(|n| TaskLogLine {
                    n: n as i64,
                    t: format!("line {n}"),
                })
                .collect())
        }

        async fn exit_status(&self) -> Result<Option<String>, Error> {
            let mut queries = self.queries.lock().unwrap();
            *queries += 1;
            Ok((*queries >= self.lines_per_query.len()).then(|| self.exitstatus.to_string()))
        }
    }

    fn expected(lines: usize) -> String {
        (1..=lines).map(|n| format!("line {n}\n")).collect()
    }

    fn follow(task: &FakeTask) -> (String, Result<(), Error>) {
        let mut out = Vec::new();
        let result =
            proxmox_async::runtime::block_on(follow_log(task, &mut out, false, Duration::ZERO));
        (String::from_utf8(out).unwrap(), result)
    }

    #[test]
    fn read_in_chunks() {
        for pbs in [false, true] {
            let task = FakeTask::new(pbs, &[1203], "OK");
            let mut out = Vec::new();
            let printed =
                proxmox_async::runtime::block_on(print_log_lines(&task, &mut out, 0, false, false))
                    .unwrap();
            assert_eq!(printed, 1203);
            assert_eq!(
                String::from_utf8(out).unwrap(),
                expected(1203),
                "pbs: {pbs}"
            );
        }
    }

    #[test]
    fn follow_growing_log_of_failed_task() {
        for pbs in [false, true] {
            let task = FakeTask::new(pbs, &[499, 500, 1001, 1250], "some error");
            let (out, result) = follow(&task);
            assert_eq!(out, expected(1250), "pbs: {pbs}");
            assert_eq!(result.unwrap_err().to_string(), "task failed - some error");
        }
    }

    #[test]
    fn follow_empty_log() {
        let task = FakeTask::new(false, &[0, 0, 1], "WARNINGS: 1");
        let (out, result) = follow(&task);
        assert_eq!(out, expected(1));
        assert!(result.is_ok());
    }
}
