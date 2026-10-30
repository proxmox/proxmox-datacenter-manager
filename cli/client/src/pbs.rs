//! PBS node commands.

use anyhow::Error;

use pbs_api_types::DATASTORE_SCHEMA;
use proxmox_router::cli::{
    CliCommand, CliCommandMap, CommandLineInterface, OutputFormat, format_and_print_result,
};
use proxmox_rrd_api_types::{RrdMode, RrdTimeframe};
use proxmox_schema::{ApiType, ArraySchema, ReturnType, Schema, api};

use pdm_api_types::NodePowerCommand;
use pdm_api_types::remotes::REMOTE_ID_SCHEMA;

use crate::{client, env, tasks};

pub fn cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert("datastore", datastore_cli())
        .insert("snapshot", snapshot_cli())
        .insert("node", node_cli())
        .insert("task", task_cli())
        .into()
}

fn datastore_cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert(
            "list",
            CliCommand::new(&API_METHOD_LIST_DATASTORES).arg_param(&["remote"]),
        )
        .insert(
            "rrddata",
            CliCommand::new(&API_METHOD_GET_PBS_DATASTORE_RRD_DATA).arg_param(&[
                "remote",
                "datastore",
                "mode",
                "timeframe",
            ]),
        )
        .into()
}

fn snapshot_cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert(
            "list",
            CliCommand::new(&API_METHOD_LIST_SNAPSHOTS).arg_param(&["remote", "datastore"]),
        )
        .into()
}

fn node_cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert(
            "reboot",
            CliCommand::new(&API_METHOD_REBOOT_NODE).arg_param(&["remote"]),
        )
        .insert(
            "rrddata",
            CliCommand::new(&API_METHOD_GET_PBS_NODE_RRD_DATA).arg_param(&[
                "remote",
                "mode",
                "timeframe",
            ]),
        )
        .insert(
            "shutdown",
            CliCommand::new(&API_METHOD_SHUTDOWN_NODE).arg_param(&["remote"]),
        )
        .into()
}

fn task_cli() -> CommandLineInterface {
    tasks::remote_cli(CliCommand::new(&API_METHOD_LIST_TASKS).arg_param(&["remote"]))
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        }
    }
)]
/// List the datastores of a PBS remote.
async fn list_datastores(remote: String) -> Result<(), Error> {
    let mut entries = client()?.pbs_list_datastores(&remote).await?;

    let output_format = env().format_args.output_format;
    if output_format == OutputFormat::Text {
        if entries.is_empty() {
            println!("No datastores configured.");
            return Ok(());
        }

        entries.sort_by(|a, b| a.name.cmp(&b.name));
        for entry in entries {
            println!("{}:", entry.name);
            if let Some(comment) = entry.comment {
                println!("    {comment}");
            }
        }
    } else {
        format_and_print_result(&entries, &output_format.to_string());
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            datastore: { schema: pbs_api_types::DATASTORE_SCHEMA },
            ns: {
                schema: pbs_api_types::BACKUP_NAMESPACE_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// List the snapshots of a PBS datastore.
async fn list_snapshots(
    remote: String,
    datastore: String,
    ns: Option<String>,
) -> Result<(), Error> {
    let mut entries = client()?
        .pbs_list_snapshots(&remote, &datastore, ns.as_deref())
        .await?;

    let output_format = env().format_args.output_format;
    if output_format == OutputFormat::Text {
        if entries.is_empty() {
            println!("No snapshots found.");
            return Ok(());
        }

        entries.sort_by(|a, b| a.backup.cmp(&b.backup));
        for entry in entries {
            let protected = if entry.protected { " (protected)" } else { "" };
            println!("{name}:{protected}", name = entry.backup);
            if let Some(owner) = entry.owner {
                println!("    owner: {owner}");
            }
            if let Some(comment) = entry.comment {
                println!("    {comment}");
            }
        }
    } else {
        format_and_print_result(&entries, &output_format.to_string());
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA
            },
            mode: {
                type: RrdMode
            },
            timeframe: {
                type: RrdTimeframe
            }
        }
    }
)]
/// Return a PBS node's metric data.
async fn get_pbs_node_rrd_data(
    remote: String,
    mode: RrdMode,
    timeframe: RrdTimeframe,
) -> Result<(), Error> {
    let config = client()?.pbs_node_rrddata(&remote, mode, timeframe).await?;

    let output_format = env().format_args.output_format;
    if output_format == OutputFormat::Text {
        println!("{}", serde_json::to_string_pretty(&config)?);
    } else {
        format_and_print_result(&config, &output_format.to_string());
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA
            },
            datastore: {
                schema: DATASTORE_SCHEMA,
            },
            mode: {
                type: RrdMode
            },
            timeframe: {
                type: RrdTimeframe
            }
        }
    }
)]
/// Return a PBS datastore's metric data.
async fn get_pbs_datastore_rrd_data(
    remote: String,
    datastore: String,
    mode: RrdMode,
    timeframe: RrdTimeframe,
) -> Result<(), Error> {
    let config = client()?
        .pbs_datastore_rrddata(&remote, &datastore, mode, timeframe)
        .await?;

    let output_format = env().format_args.output_format;
    if output_format == OutputFormat::Text {
        println!("{}", serde_json::to_string_pretty(&config)?);
    } else {
        format_and_print_result(&config, &output_format.to_string());
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        }
    }
)]
/// Reboot the server of a PBS remote. Asks for confirmation when run on a terminal.
async fn reboot_node(remote: String) -> Result<(), Error> {
    crate::confirm_action(&format!(
        "You are about to reboot the Proxmox Backup Server of remote '{remote}'.\nAre you sure \
         you want to continue?"
    ))?;
    client()?
        .pbs_node_power_command(&remote, NodePowerCommand::Reboot)
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        }
    }
)]
/// Shut down the server of a PBS remote. Asks for confirmation when run on a terminal.
async fn shutdown_node(remote: String) -> Result<(), Error> {
    crate::confirm_action(&format!(
        "You are about to shut down the Proxmox Backup Server of remote '{remote}'. Proxmox \
         Datacenter Manager cannot start it again.\nAre you sure you want to continue?"
    ))?;
    client()?
        .pbs_node_power_command(&remote, NodePowerCommand::Shutdown)
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        }
    }
)]
/// List the tasks of a PBS remote.
async fn list_tasks(remote: String) -> Result<(), Error> {
    const TASK_LIST_SCHEMA: Schema =
        ArraySchema::new("task list", &pbs_api_types::TaskListItem::API_SCHEMA).schema();

    let data = client()?.pbs_list_tasks(&remote).await?;
    tasks::print_task_list(data, &ReturnType::new(false, &TASK_LIST_SCHEMA))
}
