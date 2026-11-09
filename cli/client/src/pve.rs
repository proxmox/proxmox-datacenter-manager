//! PVE node commands.

use std::fmt;
use std::time::Duration;

use anyhow::{Error, bail, format_err};

use proxmox_client::Client;
use proxmox_router::cli::{
    CliCommand, CliCommandMap, CommandLineInterface, OutputFormat, format_and_print_result,
    format_and_print_result_full,
};
use proxmox_rrd_api_types::{RrdMode, RrdTimeframe};
use proxmox_schema::{
    ApiStringFormat, ApiType, ArraySchema, BooleanSchema, EnumEntry, ReturnType, Schema,
    StringSchema, api,
};

use pdm_api_types::pve::{PVE_CONFIG_DIGEST_SCHEMA, PVE_TAG_SCHEMA};
use pdm_api_types::remotes::REMOTE_ID_SCHEMA;
use pdm_api_types::resource::{AsResourceView, PveResource};
use pdm_api_types::{
    BULK_ACTION_GUESTS_SCHEMA, BULK_ACTION_MAX_WORKERS_SCHEMA,
    BULK_MIGRATE_WITH_LOCAL_DISKS_SCHEMA, BULK_SHUTDOWN_FORCE_STOP_SCHEMA,
    BULK_SHUTDOWN_TIMEOUT_SCHEMA, CIDR_FORMAT, DNS_NAME_FORMAT, NODE_SCHEMA, NodePowerCommand,
    RemoteUpid, SNAPSHOT_NAME_SCHEMA, VMID_SCHEMA,
};
use pdm_client::PdmClient;
use pdm_client::types::{QemuConfigMemory, UpdateLxcConfig, UpdateQemuConfig};
use pve_api_types::{ClusterResourceKind, StartQemuMigrationType};

use crate::{client, env, tasks};

pub fn cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert("bulk", bulk_cli())
        .insert("lxc", lxc_cli())
        .insert("node", node_cli())
        .insert("qemu", qemu_cli())
        .insert(
            "resources",
            CliCommand::new(&API_METHOD_CLUSTER_RESOURCES).arg_param(&["remote", "kind"]),
        )
        .insert("task", task_cli())
        .into()
}

fn bulk_cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert(
            "hibernate",
            CliCommand::new(&API_METHOD_BULK_HIBERNATE).arg_param(&["remote", "vms"]),
        )
        .insert(
            "migrate",
            CliCommand::new(&API_METHOD_BULK_MIGRATE).arg_param(&["remote", "vms"]),
        )
        .insert(
            "shutdown",
            CliCommand::new(&API_METHOD_BULK_SHUTDOWN).arg_param(&["remote", "vms"]),
        )
        .insert(
            "start",
            CliCommand::new(&API_METHOD_BULK_START).arg_param(&["remote", "vms"]),
        )
        .into()
}

fn node_cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert(
            "config",
            CliCommand::new(&API_METHOD_GET_NODE_CONFIG).arg_param(&["remote", "node"]),
        )
        .insert(
            "list",
            CliCommand::new(&API_METHOD_LIST_NODES).arg_param(&["remote"]),
        )
        .insert(
            "reboot",
            CliCommand::new(&API_METHOD_REBOOT_NODE).arg_param(&["remote", "node"]),
        )
        .insert(
            "rrddata",
            CliCommand::new(&API_METHOD_GET_NODE_RRD_DATA).arg_param(&[
                "remote",
                "node",
                "mode",
                "timeframe",
            ]),
        )
        .insert(
            "set",
            CliCommand::new(&API_METHOD_UPDATE_NODE_CONFIG).arg_param(&["remote", "node"]),
        )
        .insert(
            "shutdown",
            CliCommand::new(&API_METHOD_SHUTDOWN_NODE).arg_param(&["remote", "node"]),
        )
        .into()
}

fn qemu_cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert(
            "config",
            CliCommand::new(&API_METHOD_GET_QEMU_CONFIG).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "set",
            CliCommand::new(&API_METHOD_UPDATE_QEMU_CONFIG).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "list",
            CliCommand::new(&API_METHOD_LIST_QEMU).arg_param(&["remote"]),
        )
        .insert(
            "start",
            CliCommand::new(&API_METHOD_START_QEMU).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "shutdown",
            CliCommand::new(&API_METHOD_SHUTDOWN_QEMU).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "stop",
            CliCommand::new(&API_METHOD_STOP_QEMU).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "reboot",
            CliCommand::new(&API_METHOD_REBOOT_QEMU).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "reset",
            CliCommand::new(&API_METHOD_RESET_QEMU).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "suspend",
            CliCommand::new(&API_METHOD_SUSPEND_QEMU).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "resume",
            CliCommand::new(&API_METHOD_RESUME_QEMU).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "migrate",
            CliCommand::new(&API_METHOD_MIGRATE_QEMU).arg_param(&["remote", "vmid", "target"]),
        )
        .insert(
            "remote-migrate",
            CliCommand::new(&API_METHOD_REMOTE_MIGRATE_QEMU)
                .arg_param(&["remote", "vmid", "target"]),
        )
        .insert(
            "rrddata",
            CliCommand::new(&API_METHOD_GET_QEMU_RRD_DATA).arg_param(&[
                "remote",
                "vmid",
                "mode",
                "timeframe",
            ]),
        )
        .insert("snapshot", qemu_snapshot_cli())
        .into()
}

fn qemu_snapshot_cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert(
            "list",
            CliCommand::new(&API_METHOD_QEMU_LIST_SNAPSHOTS).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "create",
            CliCommand::new(&API_METHOD_QEMU_CREATE_SNAPSHOT)
                .arg_param(&["remote", "vmid", "snapname"]),
        )
        .insert(
            "delete",
            CliCommand::new(&API_METHOD_QEMU_DELETE_SNAPSHOT)
                .arg_param(&["remote", "vmid", "snapname"]),
        )
        .insert(
            "rollback",
            CliCommand::new(&API_METHOD_QEMU_ROLLBACK_SNAPSHOT)
                .arg_param(&["remote", "vmid", "snapname"]),
        )
        .insert(
            "update-description",
            CliCommand::new(&API_METHOD_QEMU_UPDATE_SNAPSHOT_CONFIG)
                .arg_param(&["remote", "vmid", "snapname"]),
        )
        .into()
}

fn lxc_cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert(
            "config",
            CliCommand::new(&API_METHOD_GET_LXC_CONFIG).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "set",
            CliCommand::new(&API_METHOD_UPDATE_LXC_CONFIG).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "list",
            CliCommand::new(&API_METHOD_LIST_LXC).arg_param(&["remote"]),
        )
        .insert(
            "start",
            CliCommand::new(&API_METHOD_START_LXC).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "shutdown",
            CliCommand::new(&API_METHOD_SHUTDOWN_LXC).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "stop",
            CliCommand::new(&API_METHOD_STOP_LXC).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "reboot",
            CliCommand::new(&API_METHOD_REBOOT_LXC).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "migrate",
            CliCommand::new(&API_METHOD_MIGRATE_LXC).arg_param(&["remote", "vmid", "target"]),
        )
        .insert(
            "remote-migrate",
            CliCommand::new(&API_METHOD_REMOTE_MIGRATE_LXC)
                .arg_param(&["remote", "vmid", "target"]),
        )
        .insert(
            "rrddata",
            CliCommand::new(&API_METHOD_GET_LXC_RRD_DATA).arg_param(&[
                "remote",
                "vmid",
                "mode",
                "timeframe",
            ]),
        )
        .insert("snapshot", lxc_snapshot_cli())
        .into()
}

fn lxc_snapshot_cli() -> CommandLineInterface {
    CliCommandMap::new()
        .insert(
            "list",
            CliCommand::new(&API_METHOD_LXC_LIST_SNAPSHOTS).arg_param(&["remote", "vmid"]),
        )
        .insert(
            "create",
            CliCommand::new(&API_METHOD_LXC_CREATE_SNAPSHOT)
                .arg_param(&["remote", "vmid", "snapname"]),
        )
        .insert(
            "delete",
            CliCommand::new(&API_METHOD_LXC_DELETE_SNAPSHOT)
                .arg_param(&["remote", "vmid", "snapname"]),
        )
        .insert(
            "rollback",
            CliCommand::new(&API_METHOD_LXC_ROLLBACK_SNAPSHOT)
                .arg_param(&["remote", "vmid", "snapname"]),
        )
        .insert(
            "update-description",
            CliCommand::new(&API_METHOD_LXC_UPDATE_SNAPSHOT_CONFIG)
                .arg_param(&["remote", "vmid", "snapname"]),
        )
        .into()
}

fn task_cli() -> CommandLineInterface {
    tasks::remote_cli(CliCommand::new(&API_METHOD_LIST_TASKS).arg_param(&["remote"]))
}

/// Wait for a task on a PVE remote and fail unless it finished OK or with warnings.
async fn wait_for_task(client: &PdmClient<Client>, upid: RemoteUpid) -> Result<(), Error> {
    tasks::print_upid(&upid);
    let status = client.pve_wait_for_task(&upid).await?;
    tasks::report_result(&status, status.exitstatus.as_deref().unwrap_or_default())
}

#[derive(Debug)]
enum BulkTaskOutcome {
    Finished(Box<pve_api_types::TaskStatus>),
    StartedWithoutAudit,
}

fn classify_bulk_wait_result(
    result: Result<pve_api_types::TaskStatus, proxmox_client::Error>,
) -> Result<BulkTaskOutcome, Error> {
    match result {
        Ok(status) => Ok(BulkTaskOutcome::Finished(Box::new(status))),
        Err(proxmox_client::Error::Api(http::StatusCode::FORBIDDEN, _)) => {
            Ok(BulkTaskOutcome::StartedWithoutAudit)
        }
        Err(err) => Err(err.into()),
    }
}

/// Wait for a bulk task on a PVE remote. Following its status requires `Resource.Audit` on the
/// remote, so a 403 on the wait still counts as a started task.
async fn wait_for_bulk_task(client: &PdmClient<Client>, upid: RemoteUpid) -> Result<(), Error> {
    tasks::print_upid(&upid);
    match classify_bulk_wait_result(client.pve_wait_for_task(&upid).await)? {
        BulkTaskOutcome::Finished(status) => {
            tasks::report_result(&status, status.exitstatus.as_deref().unwrap_or_default())
        }
        BulkTaskOutcome::StartedWithoutAudit => {
            let msg = format!(
                "Task started: {upid}\nFollowing its status requires Resource.Audit on remote '{}'.",
                upid.remote(),
            );
            let output_format = env().format_args.output_format;
            if output_format == OutputFormat::Text {
                println!("{msg}");
            } else {
                format_and_print_result(
                    &serde_json::json!({ "upid": upid.to_string() }),
                    &output_format.to_string(),
                );
                eprintln!("{msg}");
            }
            Ok(())
        }
    }
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        }
    }
)]
/// List all the nodes of a pve cluster.
async fn list_nodes(remote: String) -> Result<(), Error> {
    let mut entries = client()?.pve_list_nodes(&remote).await?;

    let output_format = env().format_args.output_format;
    if output_format == OutputFormat::Text {
        if entries.is_empty() {
            println!("No nodes found?");
            return Ok(());
        }

        entries.sort_by(|a, b| a.node.cmp(&b.node));
        for entry in entries {
            println!("{}: {}", entry.node, entry.status);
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
            node: { schema: NODE_SCHEMA },
        }
    }
)]
/// Reboot a node. It first shuts down its guests, except those managed by HA, which follow the HA
/// shutdown policy. Asks for confirmation when run on a terminal.
async fn reboot_node(remote: String, node: String) -> Result<(), Error> {
    crate::confirm_action(&format!(
        "You are about to reboot node '{node}' of remote '{remote}'. It first shuts down its \
         guests, except those managed by HA, which follow the HA shutdown policy.\nAre you sure \
         you want to continue?"
    ))?;
    client()?
        .pve_node_power_command(&remote, &node, NodePowerCommand::Reboot)
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
        }
    }
)]
/// Query the configuration of a node, with its notes as description.
async fn get_node_config(remote: String, node: String) -> Result<(), Error> {
    let config = client()?.pve_node_config(&remote, &node).await?;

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
            node: { schema: NODE_SCHEMA },
            description: {
                type: String,
                description: "The notes of the node, shown as Markdown. An empty value removes \
                    them.",
                max_length: 65536,
            },
            digest: {
                schema: PVE_CONFIG_DIGEST_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// Change the notes of a node, which Proxmox VE keeps as its description.
async fn update_node_config(
    remote: String,
    node: String,
    description: String,
    digest: Option<String>,
) -> Result<(), Error> {
    client()?
        .pve_node_update_notes(&remote, &node, &description, digest.as_deref())
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
        }
    }
)]
/// Shut down a node. It first shuts down its guests, except those managed by HA, which follow the
/// HA shutdown policy. Asks for confirmation when run on a terminal.
async fn shutdown_node(remote: String, node: String) -> Result<(), Error> {
    crate::confirm_action(&format!(
        "You are about to shut down node '{node}' of remote '{remote}'. It first shuts down its \
         guests, except those managed by HA, which follow the HA shutdown policy. Proxmox \
         Datacenter Manager cannot start the node again.\nAre you sure you want to continue?"
    ))?;
    client()?
        .pve_node_power_command(&remote, &node, NodePowerCommand::Shutdown)
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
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
/// Return a PVE node's metric data.
async fn get_node_rrd_data(
    remote: String,
    node: String,
    mode: RrdMode,
    timeframe: RrdTimeframe,
) -> Result<(), Error> {
    let config = client()?
        .pve_node_rrddata(&remote, &node, mode, timeframe)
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
            kind: {
                type: pve_api_types::ClusterResourceKind,
                optional: true,
            },
            remote: { schema: REMOTE_ID_SCHEMA },
        }
    }
)]
/// Query the cluster resources.
async fn cluster_resources(
    remote: String,
    kind: Option<pve_api_types::ClusterResourceKind>,
) -> Result<(), Error> {
    const CLUSTER_LIST_SCHEMA: Schema = ArraySchema::new(
        "cluster resources",
        &pve_api_types::ClusterResource::API_SCHEMA,
    )
    .schema();

    let data = client()?.pve_cluster_resources(&remote, kind).await?;

    format_and_print_result_full(
        &mut serde_json::to_value(data)?,
        &ReturnType::new(false, &CLUSTER_LIST_SCHEMA),
        &env().format_args.output_format.to_string(),
        &Default::default(),
    );
    Ok(())
}

struct FormatTagList<'a>(Vec<&'a str>);

impl fmt::Display for FormatTagList<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut tag_sep = " [";
        for tag in &self.0 {
            let (color_owned, reset_owned);
            let (mut color, mut reset) = ("", "");
            if env().use_color() {
                if let Some(rgb) = pdm_ui_shared::colors::text_to_rgb(tag) {
                    (color_owned, reset_owned) = (
                        rgb.as_ansi().to_string(),
                        pdm_ui_shared::colors::TtyResetColor.to_string(),
                    );
                    color = &color_owned;
                    reset = &reset_owned;
                }
            }
            write!(f, "{tag_sep}{color}{tag}{reset}")?;
            tag_sep = ", ";
        }
        if tag_sep == ", " {
            f.write_str("]")?;
        }
        Ok(())
    }
}

#[derive(serde::Serialize)]
struct GuestListOutput<T> {
    remote: String,
    entries: Vec<T>,
}

#[api(
    input: {
        properties: {
            remote: {
                type: Array,
                description: "List of remotes to query.",
                items: { schema: REMOTE_ID_SCHEMA },
            },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// List the QEMU VMs of a cluster.
async fn list_qemu(remote: Vec<String>, node: Option<String>) -> Result<(), Error> {
    let client = client()?;
    let remote_count = remote.len();
    let output_format = env().format_args.output_format;
    if output_format == OutputFormat::Text {
        for remote in remote {
            let mut entries = client.pve_list_qemu(&remote, node.as_deref()).await?;

            let padding = if remote_count != 1 {
                println!("{remote}:");
                "  "
            } else {
                ""
            };

            if entries.is_empty() {
                println!("{padding}No vms available");
                continue;
            }

            entries.sort_by(|a, b| a.vmid.cmp(&b.vmid));
            for entry in entries {
                print!("{padding}{}: {}", entry.vmid, entry.status);
                if let Some(name) = &entry.name {
                    print!(" ({name})");
                }
                print!("{}", FormatTagList(entry.tags().collect()));
                println!();
            }
        }
    } else {
        let mut list = Vec::new();

        for remote in remote {
            let entries = client.pve_list_qemu(&remote, node.as_deref()).await?;

            if remote_count == 1 {
                format_and_print_result(&entries, &output_format.to_string());
                return Ok(());
            }

            list.push(GuestListOutput { remote, entries });
        }

        format_and_print_result(&list, &output_format.to_string());
    }

    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            state: {
                type: pdm_api_types::ConfigurationState,
                optional: true,
            },
            snapshot: {
                schema: SNAPSHOT_NAME_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// Query the configuration of a VM.
async fn get_qemu_config(
    remote: String,
    node: Option<String>,
    vmid: u32,
    state: Option<pdm_api_types::ConfigurationState>,
    snapshot: Option<String>,
) -> Result<(), Error> {
    let config = client()?
        .pve_qemu_config(
            &remote,
            node.as_deref(),
            vmid,
            state.unwrap_or_default(),
            snapshot.as_deref(),
        )
        .await?;

    let output_format = env().format_args.output_format;
    if output_format == OutputFormat::Text {
        println!("{}", serde_json::to_string_pretty(&config)?);
    } else {
        format_and_print_result(&config, &output_format.to_string());
    }
    Ok(())
}

const QEMU_DELETABLE_PROPERTY_FORMAT: ApiStringFormat = ApiStringFormat::Enum(&[
    EnumEntry::new("sockets", "Number of CPU sockets."),
    EnumEntry::new("cores", "Number of cores per socket."),
    EnumEntry::new("cpu", "Emulated CPU type."),
    EnumEntry::new("vcpus", "Number of hotplugged vCPUs."),
    EnumEntry::new("cpulimit", "Limit of CPU usage."),
    EnumEntry::new("cpuunits", "CPU weight for a VM."),
    EnumEntry::new("numa", "Enable/disable NUMA."),
    EnumEntry::new("balloon", "Amount of target RAM for the VM in MiB."),
    EnumEntry::new("shares", "Amount of memory shares for auto-ballooning."),
    EnumEntry::new("allow-ksm", "Allow KSM memory deduplication for the VM."),
    EnumEntry::new("name", "The name of the guest."),
    EnumEntry::new("description", "The notes of the guest."),
    EnumEntry::new("tags", "The tags of the guest."),
    EnumEntry::new("onboot", "Whether the guest is started at boot."),
    EnumEntry::new("startup", "The startup and shutdown order of the guest."),
    EnumEntry::new("ostype", "Specify guest operating system."),
    EnumEntry::new("localtime", "Set the real time clock (RTC) to local time."),
    EnumEntry::new("startdate", "Set the initial date of the real time clock."),
    EnumEntry::new(
        "agent",
        "Enable/disable communication with the QEMU Guest Agent.",
    ),
    EnumEntry::new("protection", "Sets the protection flag of the VM."),
    EnumEntry::new("autostart", "Automatic restart after crash."),
    EnumEntry::new("keyboard", "Keyboard layout for VNC server."),
    EnumEntry::new(
        "migrate_downtime",
        "Set maximum tolerated downtime for migrations.",
    ),
    EnumEntry::new("migrate_speed", "Set maximum speed for migrations."),
    EnumEntry::new("reboot", "Allow reboot."),
    EnumEntry::new("tdf", "Enable/disable time drift fix."),
]);

const QEMU_DELETABLE_PROPERTY_SCHEMA: Schema =
    StringSchema::new("Setting to reset to its default.")
        .format(&QEMU_DELETABLE_PROPERTY_FORMAT)
        .schema();

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            name: {
                description: "The name of the guest.",
                format: &DNS_NAME_FORMAT,
                optional: true,
            },
            description: {
                description: "The notes of the guest, shown as Markdown.",
                max_length: 8192,
                optional: true,
            },
            tags: {
                description: "Tags of the guest. Delete 'tags' to remove all tags.",
                type: Array,
                items: { schema: PVE_TAG_SCHEMA },
                min_length: 1,
                optional: true,
            },
            onboot: {
                description: "Start the guest when the node boots.",
                optional: true,
            },
            startup: {
                description: "Startup and shutdown order and delays of the guest.",
                type: String,
                optional: true,
                type_text: "[[order=]\\d+] [,up=\\d+] [,down=\\d+]",
            },
            sockets: {
                description: "Number of CPU sockets.",
                minimum: 1,
                optional: true,
            },
            cores: {
                description: "Number of cores per socket.",
                minimum: 1,
                optional: true,
            },
            memory: {
                description: "Memory of the guest in MiB or memory property string.",
                format: &ApiStringFormat::PropertyString(&QemuConfigMemory::API_SCHEMA),
                optional: true,
            },
            delete: {
                description: "Settings to reset to their default.",
                type: Array,
                items: { schema: QEMU_DELETABLE_PROPERTY_SCHEMA },
                optional: true,
            },
            digest: {
                schema: PVE_CONFIG_DIGEST_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// Change the name, notes, tags, start at boot and startup order, CPU sockets and cores, or memory
/// of a VM. Changes that a running VM cannot apply stay pending until it is stopped and started
/// again.
#[allow(clippy::too_many_arguments)]
async fn update_qemu_config(
    remote: String,
    node: Option<String>,
    vmid: u32,
    name: Option<String>,
    description: Option<String>,
    tags: Option<Vec<String>>,
    onboot: Option<bool>,
    startup: Option<String>,
    sockets: Option<u64>,
    cores: Option<u64>,
    memory: Option<String>,
    delete: Option<Vec<String>>,
    digest: Option<String>,
) -> Result<(), Error> {
    let update = UpdateQemuConfig {
        name,
        description,
        tags,
        onboot,
        startup,
        sockets,
        cores,
        memory,
        delete,
        digest,
        ..Default::default()
    };
    client()?
        .pve_qemu_update_config(&remote, node.as_deref(), vmid, &update)
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        }
    }
)]
/// Start a VM.
async fn start_qemu(remote: String, node: Option<String>, vmid: u32) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_qemu_start(&remote, node.as_deref(), vmid)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        }
    }
)]
/// Shutdown a VM.
async fn shutdown_qemu(remote: String, node: Option<String>, vmid: u32) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_qemu_shutdown(&remote, node.as_deref(), vmid)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            "overrule-shutdown": {
                description: "Abort active shutdown tasks of the guest before stopping it. \
                    Requires Proxmox VE 8.2 or newer, not applicable to guests managed by HA.",
                optional: true,
            },
        }
    }
)]
/// Stop a VM abruptly.
async fn stop_qemu(
    remote: String,
    node: Option<String>,
    vmid: u32,
    overrule_shutdown: Option<bool>,
) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_qemu_stop(&remote, node.as_deref(), vmid, overrule_shutdown)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        }
    }
)]
/// Reboot a VM by shutting it down and starting it again, which applies pending changes.
async fn reboot_qemu(remote: String, node: Option<String>, vmid: u32) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_qemu_reboot(&remote, node.as_deref(), vmid)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        }
    }
)]
/// Reset a VM immediately, like pressing the reset button of a computer.
async fn reset_qemu(remote: String, node: Option<String>, vmid: u32) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_qemu_reset(&remote, node.as_deref(), vmid)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            todisk: {
                description: "Hibernate the VM: save its memory to disk and stop it, instead of \
                    pausing it. Starting the VM resumes it.",
                optional: true,
                default: false,
            },
        }
    }
)]
/// Pause a VM, or hibernate it.
async fn suspend_qemu(
    remote: String,
    node: Option<String>,
    vmid: u32,
    todisk: bool,
) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_qemu_suspend(&remote, node.as_deref(), vmid, todisk)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        }
    }
)]
/// Resume a paused or hibernated VM.
async fn resume_qemu(remote: String, node: Option<String>, vmid: u32) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_qemu_resume(&remote, node.as_deref(), vmid)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            target: { schema: NODE_SCHEMA },
            bwlimit: {
                description: "Override I/O bandwidth limit (in KiB/s).",
                optional: true,
            },
            online: {
                type: bool,
                description: "Perform an online migration if the vm is running.",
                optional: true,
            },
            force: {
                type: bool,
                description: "Allow migrating a VM with local devices.",
                optional: true,
            },
            "with-local-disks": {
                description: "Enable live storage migration for local disks.",
                optional: true,
            },
            "migration-network": {
                description: "CIDR of the (sub) network that is used for migration.",
                type: String,
                format: &CIDR_FORMAT,
                optional: true,
            },
            "migration-type": {
                type: StartQemuMigrationType,
                optional: true,
            },
            "map-storage": {
                type: Array,
                optional: true,
                description: "Mapping of source storages to ones on the target node.",
                items: {
                    type: String,
                    description: "Map a source storage to a target storage.",
                    type_text: "FROM:TO,...",
                },
            },
        }
    }
)]
#[allow(clippy::too_many_arguments)]
/// Migrate a VM to a different node of the same cluster.
async fn migrate_qemu(
    remote: String,
    node: Option<String>,
    vmid: u32,
    target: String,
    bwlimit: Option<u64>,
    online: Option<bool>,
    force: Option<bool>,
    with_local_disks: Option<bool>,
    migration_network: Option<String>,
    migration_type: Option<StartQemuMigrationType>,
    map_storage: Option<Vec<String>>,
) -> Result<(), Error> {
    let mut params = pdm_client::MigrateQemu::new();
    if let Some(bwlimit) = bwlimit {
        params = params.bwlimit(bwlimit);
    }
    if let Some(online) = online {
        params = params.online(online);
    }
    if let Some(force) = force {
        params = params.force(force);
    }
    if let Some(with_local_disks) = with_local_disks {
        params = params.with_local_disks(with_local_disks);
    }
    if let Some(migration_network) = migration_network {
        params = params.migration_network(migration_network);
    }
    if let Some(migration_type) = migration_type {
        params = params.migration_type(migration_type);
    }
    for mapping in map_storage.into_iter().flatten() {
        let pos = mapping
            .find(':')
            .ok_or_else(|| format_err!("missing ':' in storage mapping {mapping:?}"))?;
        params = params.map_storage(&mapping[..pos], &mapping[(pos + 1)..]);
    }

    let client = client()?;
    let upid = client
        .pve_qemu_migrate(&remote, node.as_deref(), vmid, target, params)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            target: { schema: REMOTE_ID_SCHEMA },
            "target-vmid": {
                optional: true,
                schema: VMID_SCHEMA,
            },
            delete: {
                description: "Delete the original VM and related data after successful migration.",
                optional: true,
            },
            online: {
                type: bool,
                description: "Perform an online migration if the vm is running.",
                optional: true,
            },
            "map-storage": {
                type: Array,
                description: "Mapping of source storages to ones on the target cluster.",
                items: {
                    type: String,
                    description: "Map a source storage to a target storage.",
                    type_text: "FROM:TO,...",
                },
            },
            "map-bridge": {
                type: Array,
                description: "Mapping of source network bridges to ones on the target cluster.",
                items: {
                    type: String,
                    description: "Map a source network bridge to a target bridge.",
                    type_text: "FROM:TO,...",
                },
            },
            bwlimit: {
                description: "Override I/O bandwidth limit (in KiB/s).",
                optional: true,
            },
        }
    }
)]
#[allow(clippy::too_many_arguments)]
/// Migrate a VM to a different cluster.
async fn remote_migrate_qemu(
    remote: String,
    node: Option<String>,
    vmid: u32,
    target: String,
    target_vmid: Option<u32>,
    online: Option<bool>,
    delete: Option<bool>,
    map_storage: Vec<String>,
    map_bridge: Vec<String>,
    bwlimit: Option<u64>,
) -> Result<(), Error> {
    let mut params = pdm_client::RemoteMigrateQemu::new();
    if let Some(online) = online {
        params = params.online(online);
    }
    if let Some(delete) = delete {
        params = params.delete_source(delete);
    }
    if let Some(bwlimit) = bwlimit {
        params = params.bwlimit(bwlimit);
    }
    if let Some(target_vmid) = target_vmid {
        params = params.target_vmid(target_vmid);
    }
    for mapping in map_storage {
        let pos = mapping
            .find(':')
            .ok_or_else(|| format_err!("missing ':' in storage mapping {mapping:?}"))?;
        params = params.map_storage(&mapping[..pos], &mapping[(pos + 1)..]);
    }
    for mapping in map_bridge {
        let pos = mapping
            .find(':')
            .ok_or_else(|| format_err!("missing ':' in bridge mapping {mapping:?}"))?;
        params = params.map_bridge(&mapping[..pos], &mapping[(pos + 1)..]);
    }

    let client = client()?;
    let upid = client
        .pve_qemu_remote_migrate(&remote, node.as_deref(), vmid, target, None, params)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vmid: {
                schema: VMID_SCHEMA,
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
/// Return a VM's metric data.
async fn get_qemu_rrd_data(
    remote: String,
    vmid: u32,
    mode: RrdMode,
    timeframe: RrdTimeframe,
) -> Result<(), Error> {
    let config = client()?
        .pve_qemu_rrddata(&remote, vmid, mode, timeframe)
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
            remote: {
                type: Array,
                description: "List of remotes to query.",
                items: { schema: REMOTE_ID_SCHEMA },
            },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// List the LXC containers of a cluster.
async fn list_lxc(remote: Vec<String>, node: Option<String>) -> Result<(), Error> {
    let client = client()?;
    let remote_count = remote.len();

    let output_format = env().format_args.output_format;
    if output_format == OutputFormat::Text {
        for remote in remote {
            let mut entries = client.pve_list_lxc(&remote, node.as_deref()).await?;
            let padding = if remote_count != 1 {
                println!("{remote}:");
                "  "
            } else {
                ""
            };

            if entries.is_empty() {
                println!("{padding}No containers available");
                continue;
            }

            entries.sort_by(|a, b| a.vmid.cmp(&b.vmid));
            for entry in entries {
                print!("{padding}{}: {}", entry.vmid, entry.status);
                if let Some(name) = &entry.name {
                    print!(" ({name})");
                }
                print!("{}", FormatTagList(entry.tags().collect()));
                println!();
            }
        }
    } else {
        let mut list = Vec::new();
        for remote in remote {
            let entries = client.pve_list_lxc(&remote, node.as_deref()).await?;

            if remote_count == 1 {
                format_and_print_result(&entries, &output_format.to_string());
                return Ok(());
            }

            list.push(GuestListOutput { remote, entries });
        }

        format_and_print_result(&list, &output_format.to_string());
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            state: {
                type: pdm_api_types::ConfigurationState,
                optional: true,
            },
            snapshot: {
                schema: SNAPSHOT_NAME_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// Query the configuration of a container.
async fn get_lxc_config(
    remote: String,
    node: Option<String>,
    vmid: u32,
    state: Option<pdm_api_types::ConfigurationState>,
    snapshot: Option<String>,
) -> Result<(), Error> {
    let config = client()?
        .pve_lxc_config(
            &remote,
            node.as_deref(),
            vmid,
            state.unwrap_or_default(),
            snapshot.as_deref(),
        )
        .await?;

    let output_format = env().format_args.output_format;
    if output_format == OutputFormat::Text {
        println!("{}", serde_json::to_string_pretty(&config)?);
    } else {
        format_and_print_result(&config, &output_format.to_string());
    }
    Ok(())
}

const LXC_DELETABLE_PROPERTY_FORMAT: ApiStringFormat = ApiStringFormat::Enum(&[
    EnumEntry::new("cores", "The CPU core limit of the container."),
    EnumEntry::new("cpulimit", "Limit of CPU usage."),
    EnumEntry::new("cpuunits", "CPU weight for a container."),
    EnumEntry::new("swap", "The swap of the container in MiB."),
    EnumEntry::new("hostname", "The host name of the container."),
    EnumEntry::new("description", "The notes of the guest."),
    EnumEntry::new("tags", "The tags of the guest."),
    EnumEntry::new("onboot", "Whether the guest is started at boot."),
    EnumEntry::new("startup", "The startup and shutdown order of the guest."),
    EnumEntry::new("console", "Attach a console device to the container."),
    EnumEntry::new(
        "tty",
        "Specify the number of tty available to the container.",
    ),
    EnumEntry::new("cmode", "Console mode."),
    EnumEntry::new("protection", "Sets the protection flag of the container."),
    EnumEntry::new("timezone", "Time zone to use in the container."),
    EnumEntry::new("debug", "Try to be more verbose."),
]);

const LXC_DELETABLE_PROPERTY_SCHEMA: Schema = StringSchema::new("Setting to reset to its default.")
    .format(&LXC_DELETABLE_PROPERTY_FORMAT)
    .schema();

#[cfg(test)]
mod delete_schema_tests {
    use proxmox_schema::ApiStringFormat;

    use super::{LXC_DELETABLE_PROPERTY_FORMAT, QEMU_DELETABLE_PROPERTY_FORMAT};

    #[test]
    fn guest_delete_formats_cover_server_allowlists() {
        let ApiStringFormat::Enum(qemu) = QEMU_DELETABLE_PROPERTY_FORMAT else {
            unreachable!();
        };
        assert_eq!(qemu.len(), 26);
        assert!(qemu.iter().any(|entry| entry.value == "cores"));
        assert!(qemu.iter().any(|entry| entry.value == "balloon"));
        assert!(!qemu.iter().any(|entry| entry.value == "memory"));

        let ApiStringFormat::Enum(lxc) = LXC_DELETABLE_PROPERTY_FORMAT else {
            unreachable!();
        };
        assert_eq!(lxc.len(), 15);
        assert!(lxc.iter().any(|entry| entry.value == "hostname"));
        assert!(lxc.iter().any(|entry| entry.value == "timezone"));
        assert!(!lxc.iter().any(|entry| entry.value == "memory"));
    }
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            hostname: {
                description: "The host name of the container.",
                format: &DNS_NAME_FORMAT,
                max_length: 255,
                optional: true,
            },
            description: {
                description: "The notes of the guest, shown as Markdown.",
                max_length: 8192,
                optional: true,
            },
            tags: {
                description: "Tags of the guest. Delete 'tags' to remove all tags.",
                type: Array,
                items: { schema: PVE_TAG_SCHEMA },
                min_length: 1,
                optional: true,
            },
            onboot: {
                description: "Start the guest when the node boots.",
                optional: true,
            },
            startup: {
                description: "Startup and shutdown order and delays of the guest.",
                type: String,
                optional: true,
                type_text: "[[order=]\\d+] [,up=\\d+] [,down=\\d+]",
            },
            cores: {
                description: "Number of CPU cores of the container.",
                minimum: 1,
                maximum: 8192,
                optional: true,
            },
            memory: {
                description: "Memory of the container in MiB.",
                minimum: 16,
                optional: true,
            },
            swap: {
                description: "Swap of the container in MiB.",
                minimum: 0,
                optional: true,
            },
            delete: {
                description: "Settings to reset to their default.",
                type: Array,
                items: { schema: LXC_DELETABLE_PROPERTY_SCHEMA },
                optional: true,
            },
            digest: {
                schema: PVE_CONFIG_DIGEST_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// Change the host name, notes, tags, start at boot and startup order, CPU cores, or memory and
/// swap of a container. Changes that a running container cannot apply stay pending until it is
/// stopped and started again.
#[allow(clippy::too_many_arguments)]
async fn update_lxc_config(
    remote: String,
    node: Option<String>,
    vmid: u32,
    hostname: Option<String>,
    description: Option<String>,
    tags: Option<Vec<String>>,
    onboot: Option<bool>,
    startup: Option<String>,
    cores: Option<u16>,
    memory: Option<u64>,
    swap: Option<u64>,
    delete: Option<Vec<String>>,
    digest: Option<String>,
) -> Result<(), Error> {
    let update = UpdateLxcConfig {
        hostname,
        description,
        tags,
        onboot,
        startup,
        cores,
        memory,
        swap,
        delete,
        digest,
        ..Default::default()
    };
    client()?
        .pve_lxc_update_config(&remote, node.as_deref(), vmid, &update)
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        }
    }
)]
/// Start a container.
async fn start_lxc(remote: String, node: Option<String>, vmid: u32) -> Result<(), Error> {
    let client = client()?;
    let upid = client.pve_lxc_start(&remote, node.as_deref(), vmid).await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        }
    }
)]
/// Shutdown a container.
async fn shutdown_lxc(remote: String, node: Option<String>, vmid: u32) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_lxc_shutdown(&remote, node.as_deref(), vmid)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            "overrule-shutdown": {
                description: "Abort active shutdown tasks of the guest before stopping it. \
                    Requires Proxmox VE 8.2 or newer, not applicable to guests managed by HA.",
                optional: true,
            },
        }
    }
)]
/// Stop a container abruptly.
async fn stop_lxc(
    remote: String,
    node: Option<String>,
    vmid: u32,
    overrule_shutdown: Option<bool>,
) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_lxc_stop(&remote, node.as_deref(), vmid, overrule_shutdown)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        }
    }
)]
/// Reboot a container by shutting it down and starting it again, which applies pending changes.
async fn reboot_lxc(remote: String, node: Option<String>, vmid: u32) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_lxc_reboot(&remote, node.as_deref(), vmid)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            target: { schema: NODE_SCHEMA },
            bwlimit: {
                description: "Override I/O bandwidth limit (in KiB/s).",
                optional: true,
            },
            online: {
                type: bool,
                description: "Perform an online migration if the container is running.",
                optional: true,
            },
            restart: {
                description: "Perform a restart-migration.",
                optional: true,
                default: false,
            },
            "map-storage": {
                type: Array,
                optional: true,
                description: "Mapping of source storages to ones on the target node.",
                items: {
                    type: String,
                    description: "Map a source storage to a target storage.",
                    type_text: "FROM:TO,...",
                },
            },
            timeout: {
                description: "Add a shutdown timeout for the restart-migration.",
                optional: true,
            },
        }
    }
)]
#[allow(clippy::too_many_arguments)]
/// Migrate a container to a different node in the same cluster.
async fn migrate_lxc(
    remote: String,
    node: Option<String>,
    vmid: u32,
    target: String,
    bwlimit: Option<u64>,
    online: Option<bool>,
    restart: bool,
    map_storage: Option<Vec<String>>,
    timeout: Option<u64>,
) -> Result<(), Error> {
    let mut params = pdm_client::MigrateLxc::new();
    if let Some(bwlimit) = bwlimit {
        params = params.bwlimit(bwlimit);
    }
    if let Some(online) = online {
        params = params.online(online);
    }
    if restart {
        params = params.restart(true, timeout.map(Duration::from_secs));
    }
    for mapping in map_storage.into_iter().flatten() {
        let pos = mapping
            .find(':')
            .ok_or_else(|| format_err!("missing ':' in storage mapping {mapping:?}"))?;
        params = params.map_storage(&mapping[..pos], &mapping[(pos + 1)..]);
    }

    let client = client()?;
    let upid = client
        .pve_lxc_migrate(&remote, node.as_deref(), vmid, target, params)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            target: { schema: REMOTE_ID_SCHEMA },
            "target-vmid": {
                optional: true,
                schema: VMID_SCHEMA,
            },
            delete: {
                description: "Delete the original container after a successful migration.",
                optional: true,
            },
            online: {
                type: bool,
                description: "Perform an online migration if the container is running.",
                optional: true,
            },
            "map-storage": {
                type: Array,
                description: "Mapping of source storages to ones on the target cluster.",
                items: {
                    type: String,
                    description: "Map a source storage to a target storage.",
                    type_text: "FROM:TO,...",
                },
            },
            "map-bridge": {
                type: Array,
                description: "Mapping of source network bridges to ones on the target cluster.",
                items: {
                    type: String,
                    description: "Map a source network bridge to a target bridge.",
                    type_text: "FROM:TO,...",
                },
            },
            bwlimit: {
                description: "Override I/O bandwidth limit (in KiB/s).",
                optional: true,
            },
            restart: {
                description: "Perform a restart-migration.",
                optional: true,
                default: false,
            },
            timeout: {
                description: "Add a shutdown timeout for the restart-migration.",
                optional: true,
            },
        }
    }
)]
#[allow(clippy::too_many_arguments)]
/// Migrate a container to a different cluster.
async fn remote_migrate_lxc(
    remote: String,
    node: Option<String>,
    vmid: u32,
    target: String,
    target_vmid: Option<u32>,
    online: Option<bool>,
    delete: Option<bool>,
    map_storage: Vec<String>,
    map_bridge: Vec<String>,
    bwlimit: Option<u64>,
    restart: bool,
    timeout: Option<u64>,
) -> Result<(), Error> {
    let mut params = pdm_client::RemoteMigrateLxc::new();
    if let Some(online) = online {
        params = params.online(online);
    }
    if let Some(delete) = delete {
        params = params.delete_source(delete);
    }
    if let Some(bwlimit) = bwlimit {
        params = params.bwlimit(bwlimit);
    }
    if let Some(target_vmid) = target_vmid {
        params = params.target_vmid(target_vmid);
    }
    if restart {
        params = params.restart(true, timeout.map(Duration::from_secs));
    }
    for mapping in map_storage {
        let pos = mapping
            .find(':')
            .ok_or_else(|| format_err!("missing ':' in storage mapping {mapping:?}"))?;
        params = params.map_storage(&mapping[..pos], &mapping[(pos + 1)..]);
    }
    for mapping in map_bridge {
        let pos = mapping
            .find(':')
            .ok_or_else(|| format_err!("missing ':' in bridge mapping {mapping:?}"))?;
        params = params.map_bridge(&mapping[..pos], &mapping[(pos + 1)..]);
    }

    let client = client()?;
    let upid = client
        .pve_lxc_remote_migrate(&remote, node.as_deref(), vmid, target, None, params)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vmid: {
                schema: VMID_SCHEMA,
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
/// Return a CT's metric data.
async fn get_lxc_rrd_data(
    remote: String,
    vmid: u32,
    mode: RrdMode,
    timeframe: RrdTimeframe,
) -> Result<(), Error> {
    let config = client()?
        .pve_lxc_rrddata(&remote, vmid, mode, timeframe)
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
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
        }
    }
)]
/// List the tasks of a cluster.
async fn list_tasks(remote: String, node: Option<String>) -> Result<(), Error> {
    const TASK_LIST_SCHEMA: Schema =
        ArraySchema::new("task list", &pve_api_types::ListTasksResponse::API_SCHEMA).schema();

    let data = client()?.pve_list_tasks(&remote, node.as_deref()).await?;
    tasks::print_task_list(data, &ReturnType::new(false, &TASK_LIST_SCHEMA))
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
        },
    },
)]
/// List the snapshots of a QEMU guest.
async fn qemu_list_snapshots(remote: String, node: Option<String>, vmid: u32) -> Result<(), Error> {
    const SNAPSHOT_LIST_SCHEMA: Schema =
        ArraySchema::new("snapshot list", &pve_api_types::QemuSnapshot::API_SCHEMA).schema();

    let list = client()?
        .pve_qemu_list_snapshots(&remote, node.as_deref(), vmid)
        .await?;
    format_and_print_result_full(
        &mut serde_json::to_value(list)?,
        &ReturnType::new(false, &SNAPSHOT_LIST_SCHEMA),
        &env().format_args.output_format.to_string(),
        &Default::default(),
    );
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
            description: {
                type: String,
                optional: true,
                description: "A textual description or comment.",
            },
            vmstate: { type: bool, optional: true, description: "Include the VM's RAM state." },
        },
    },
)]
/// Create a snapshot of a QEMU guest.
async fn qemu_create_snapshot(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
    description: Option<String>,
    vmstate: Option<bool>,
) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_qemu_snapshot_create(
            &remote,
            node.as_deref(),
            vmid,
            &snapname,
            description.as_deref(),
            vmstate,
        )
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
        },
    },
)]
/// Delete a snapshot of a QEMU guest.
async fn qemu_delete_snapshot(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_qemu_snapshot_delete(&remote, node.as_deref(), vmid, &snapname)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
            start: {
                type: bool,
                optional: true,
                description: "Start the guest after a successful rollback.",
            },
        },
    },
)]
/// Roll back a QEMU guest to a snapshot (destructive: reverts disk and config to it).
async fn qemu_rollback_snapshot(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
    start: Option<bool>,
) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_qemu_snapshot_rollback(&remote, node.as_deref(), vmid, &snapname, start)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
            description: {
                type: String,
                description: "The new description; pass an empty string to clear.",
                optional: true,
            },
        },
    },
)]
/// Update a QEMU snapshot's description.
async fn qemu_update_snapshot_config(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
    description: Option<String>,
) -> Result<(), Error> {
    let client = client()?;
    client
        .pve_qemu_snapshot_update_config(
            &remote,
            node.as_deref(),
            vmid,
            &snapname,
            description.as_deref(),
        )
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
        },
    },
)]
/// List the snapshots of an LXC guest.
async fn lxc_list_snapshots(remote: String, node: Option<String>, vmid: u32) -> Result<(), Error> {
    const SNAPSHOT_LIST_SCHEMA: Schema =
        ArraySchema::new("snapshot list", &pve_api_types::LxcSnapshot::API_SCHEMA).schema();

    let list = client()?
        .pve_lxc_list_snapshots(&remote, node.as_deref(), vmid)
        .await?;
    format_and_print_result_full(
        &mut serde_json::to_value(list)?,
        &ReturnType::new(false, &SNAPSHOT_LIST_SCHEMA),
        &env().format_args.output_format.to_string(),
        &Default::default(),
    );
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
            description: {
                type: String,
                optional: true,
                description: "A textual description or comment.",
            },
        },
    },
)]
/// Create a snapshot of an LXC guest.
async fn lxc_create_snapshot(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
    description: Option<String>,
) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_lxc_snapshot_create(
            &remote,
            node.as_deref(),
            vmid,
            &snapname,
            description.as_deref(),
        )
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
        },
    },
)]
/// Delete a snapshot of an LXC guest.
async fn lxc_delete_snapshot(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_lxc_snapshot_delete(&remote, node.as_deref(), vmid, &snapname)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
            start: {
                type: bool,
                optional: true,
                description: "Start the container after a successful rollback.",
            },
        },
    },
)]
/// Roll back an LXC guest to a snapshot (destructive: reverts disk and config to it).
async fn lxc_rollback_snapshot(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
    start: Option<bool>,
) -> Result<(), Error> {
    let client = client()?;
    let upid = client
        .pve_lxc_snapshot_rollback(&remote, node.as_deref(), vmid, &snapname, start)
        .await?;
    wait_for_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
            description: {
                type: String,
                description: "The new description; pass an empty string to clear.",
                optional: true,
            },
        },
    },
)]
/// Update an LXC snapshot's description.
async fn lxc_update_snapshot_config(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
    description: Option<String>,
) -> Result<(), Error> {
    let client = client()?;
    client
        .pve_lxc_snapshot_update_config(
            &remote,
            node.as_deref(),
            vmid,
            &snapname,
            description.as_deref(),
        )
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vms: {
                schema: BULK_ACTION_GUESTS_SCHEMA,
                optional: true,
            },
            tag: {
                schema: BULK_ACTION_TAG_SCHEMA,
                optional: true,
            },
            "max-workers": {
                schema: BULK_ACTION_MAX_WORKERS_SCHEMA,
                optional: true,
            },
        },
    },
)]
/// Start guests with the cluster-wide bulk start of Proxmox VE (requires pve-manager 9.0.13 or
/// newer), also those not set to start at boot. Explicit guest IDs are passed directly to the API;
/// `--tag` omits templates. Proxmox VE skips other running guests, except paused virtual machines
/// which are resumed, while a running container fails its step in the task.
async fn bulk_start(
    remote: String,
    vms: Option<Vec<u32>>,
    tag: Option<String>,
    max_workers: Option<u8>,
) -> Result<(), Error> {
    let client = client()?;
    let vmids = bulk_action_guests(&client, &remote, vms, tag, BulkCommand::Start, false).await?;
    let upid = client.pve_bulk_start(&remote, &vmids, max_workers).await?;
    wait_for_bulk_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vms: {
                schema: BULK_ACTION_GUESTS_SCHEMA,
                optional: true,
            },
            tag: {
                schema: BULK_ACTION_TAG_SCHEMA,
                optional: true,
            },
            "force-stop": {
                schema: BULK_SHUTDOWN_FORCE_STOP_SCHEMA,
                optional: true,
            },
            timeout: {
                schema: BULK_SHUTDOWN_TIMEOUT_SCHEMA,
                optional: true,
            },
            "max-workers": {
                schema: BULK_ACTION_MAX_WORKERS_SCHEMA,
                optional: true,
            },
        },
    },
)]
/// Shut down guests with the cluster-wide bulk shutdown of Proxmox VE (requires pve-manager 9.0.13
/// or newer). Explicit guest IDs are passed directly to the API; `--tag` omits templates. Proxmox
/// VE skips templates and stopped guests; guests still running after the timeout (and paused
/// virtual machines) are stopped unless `--force-stop false` is passed.
async fn bulk_shutdown(
    remote: String,
    vms: Option<Vec<u32>>,
    tag: Option<String>,
    force_stop: Option<bool>,
    timeout: Option<u16>,
    max_workers: Option<u8>,
) -> Result<(), Error> {
    let client = client()?;
    let force_stop = force_stop.unwrap_or(true);
    let vmids = bulk_action_guests(
        &client,
        &remote,
        vms,
        tag,
        BulkCommand::Shutdown,
        force_stop,
    )
    .await?;
    let upid = client
        .pve_bulk_shutdown(&remote, &vmids, Some(force_stop), timeout, max_workers)
        .await?;
    wait_for_bulk_task(&client, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vms: {
                schema: BULK_ACTION_GUESTS_SCHEMA,
                optional: true,
            },
            tag: {
                schema: BULK_ACTION_TAG_SCHEMA,
                optional: true,
            },
            "max-workers": {
                schema: BULK_ACTION_MAX_WORKERS_SCHEMA,
                optional: true,
            },
        },
    },
)]
/// Hibernate virtual machines with the cluster-wide bulk suspend of Proxmox VE (requires
/// pve-manager 9.0.13 or newer), which saves their memory to disk and stops them. Explicit guest
/// IDs are passed directly to the API; `--tag` omits templates and containers. Proxmox VE skips
/// containers, templates, and non-running guests, and refuses HA-managed guests.
async fn bulk_hibernate(
    remote: String,
    vms: Option<Vec<u32>>,
    tag: Option<String>,
    max_workers: Option<u8>,
) -> Result<(), Error> {
    let client = client()?;
    let vmids =
        bulk_action_guests(&client, &remote, vms, tag, BulkCommand::Hibernate, false).await?;
    let upid = client
        .pve_bulk_hibernate(&remote, &vmids, max_workers)
        .await?;
    wait_for_bulk_task(&client, upid).await
}

const CLI_BULK_MIGRATE_ONLINE_SCHEMA: Schema = BooleanSchema::new(
    "Enable live migration for running virtual machines and restart migration for running \
     containers.",
)
.default(true)
.schema();

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vms: {
                schema: BULK_ACTION_GUESTS_SCHEMA,
                optional: true,
            },
            tag: {
                schema: BULK_ACTION_TAG_SCHEMA,
                optional: true,
            },
            target: { schema: NODE_SCHEMA },
            online: {
                schema: CLI_BULK_MIGRATE_ONLINE_SCHEMA,
                optional: true,
            },
            "with-local-disks": {
                schema: BULK_MIGRATE_WITH_LOCAL_DISKS_SCHEMA,
                optional: true,
            },
            "max-workers": {
                schema: BULK_ACTION_MAX_WORKERS_SCHEMA,
                optional: true,
            },
        },
    },
)]
/// Migrate guests of a remote to a target node in the same cluster with the cluster-wide bulk
/// migrate of Proxmox VE (requires pve-manager 9.0.13 or newer). Templates are included as in
/// Proxmox VE, and guests already on the target node are skipped. By default (`--online true`),
/// running virtual machines are migrated live and running containers use restart migration.
async fn bulk_migrate(
    remote: String,
    vms: Option<Vec<u32>>,
    tag: Option<String>,
    target: String,
    online: Option<bool>,
    with_local_disks: Option<bool>,
    max_workers: Option<u8>,
) -> Result<(), Error> {
    let client = client()?;
    let vmids = bulk_action_guests(
        &client,
        &remote,
        vms,
        tag,
        BulkCommand::Migrate(&target),
        false,
    )
    .await?;
    let upid = client
        .pve_bulk_migrate(
            &remote,
            &vmids,
            &target,
            Some(online.unwrap_or(true)),
            with_local_disks,
            max_workers,
        )
        .await?;
    wait_for_bulk_task(&client, upid).await
}

const BULK_ACTION_TAG_SCHEMA: Schema = StringSchema::new(
    "Act on the guests of the remote with this tag instead of on a list of guests (power actions \
     omit templates). Requires Resource.Audit on the remote and asks for confirmation on a \
     terminal.",
)
.schema();

#[derive(Clone, Copy)]
enum BulkCommand<'a> {
    Start,
    Shutdown,
    Hibernate,
    Migrate(&'a str),
}

impl BulkCommand<'_> {
    fn include_templates(self) -> bool {
        matches!(self, BulkCommand::Migrate(_))
    }

    fn include_containers(self) -> bool {
        !matches!(self, BulkCommand::Hibernate)
    }

    fn header(self, remote: &str) -> String {
        match self {
            BulkCommand::Start => format!("Guests of remote '{remote}' to start:"),
            BulkCommand::Shutdown => format!("Guests of remote '{remote}' to shut down:"),
            BulkCommand::Hibernate => {
                format!("Virtual machines of remote '{remote}' to hibernate:")
            }
            BulkCommand::Migrate(target) => {
                format!("Guests of remote '{remote}' to migrate to '{target}':")
            }
        }
    }
}

fn is_template(guest: &PveResource) -> bool {
    match guest {
        PveResource::Qemu(qemu) => qemu.template,
        PveResource::Lxc(lxc) => lxc.template,
        _ => false,
    }
}

struct TaggedSelection {
    guests: Vec<PveResource>,
    skipped_containers: usize,
}

/// Returns the guests in `resources` with `tag` (matching exactly, ignoring case), sorted by
/// VMID, omitting templates unless `include_templates` is set and omitting containers unless
/// `include_containers` is set.
fn select_tagged_guests(
    remote: &str,
    resources: Vec<PveResource>,
    tag: &str,
    include_templates: bool,
    include_containers: bool,
) -> Result<TaggedSelection, Error> {
    let mut matched: Vec<PveResource> = resources
        .into_iter()
        .filter(|guest| {
            let view = guest.as_resource_view();
            (include_templates || !is_template(guest))
                && view.vmid().is_some()
                && view.tags().iter().any(|t| t.eq_ignore_ascii_case(tag))
        })
        .collect();
    matched.sort_by_key(vmid_of);
    matched.dedup_by_key(|guest| vmid_of(guest));

    let mut skipped_containers = 0;
    let guests: Vec<PveResource> = if include_containers {
        matched
    } else {
        let mut vms = Vec::with_capacity(matched.len());
        for guest in matched {
            if matches!(guest, PveResource::Lxc(_)) {
                skipped_containers += 1;
            } else {
                vms.push(guest);
            }
        }
        vms
    };

    if guests.is_empty() {
        if skipped_containers > 0 {
            bail!(
                "only containers of remote '{remote}' have the tag '{tag}', and hibernation \
                 applies to virtual machines only"
            );
        }
        bail!("no guest of remote '{remote}' has the tag '{tag}'");
    }
    Ok(TaggedSelection {
        guests,
        skipped_containers,
    })
}

fn vmid_of(guest: &PveResource) -> u32 {
    guest.as_resource_view().vmid().unwrap_or_default()
}

fn describe_guest(guest: &PveResource) -> String {
    let view = guest.as_resource_view();
    let vmid = view.vmid().unwrap_or_default();
    let node = view.node().unwrap_or_default();
    format!("{} ({vmid}) on node '{node}'", view.name())
}

/// Passes explicit VMIDs through without listing cluster resources, or resolves `--tag` against
/// the remote's resources, prints the matching guests, and confirms when run on a terminal.
async fn bulk_action_guests(
    client: &PdmClient<Client>,
    remote: &str,
    vms: Option<Vec<u32>>,
    tag: Option<String>,
    command: BulkCommand<'_>,
    force_stop: bool,
) -> Result<Vec<u32>, Error> {
    let tag = match (vms, tag) {
        (Some(vms), None) => return Ok(vms),
        (None, Some(tag)) => tag,
        _ => bail!("pass either guest IDs or a tag"),
    };
    let resources = client
        .pve_cluster_resources(remote, Some(ClusterResourceKind::Vm))
        .await?;
    let selection = select_tagged_guests(
        remote,
        resources,
        &tag,
        command.include_templates(),
        command.include_containers(),
    )?;

    let mut text = format!("{}\n", command.header(remote));
    for guest in &selection.guests {
        text.push_str(&format!("  {}\n", describe_guest(guest)));
    }
    if selection.skipped_containers > 0 {
        let noun = if selection.skipped_containers == 1 {
            "container"
        } else {
            "containers"
        };
        text.push_str(&format!(
            "Note: omitted {} {noun} (hibernation applies to virtual machines only).\n",
            selection.skipped_containers,
        ));
    }
    if env().format_args.output_format == OutputFormat::Text {
        print!("{text}");
    } else {
        eprint!("{text}");
    }

    let prompt = match command {
        BulkCommand::Shutdown if force_stop => {
            "Guests still running after the timeout are stopped. Are you sure you want to \
             continue?"
        }
        _ => "Are you sure you want to continue?",
    };
    crate::confirm_action(prompt)?;

    Ok(selection.guests.iter().map(vmid_of).collect())
}

#[cfg(test)]
mod tests {
    use pdm_api_types::resource::{PveLxcResource, PveQemuResource};

    use super::*;

    fn qemu(vmid: u32, tags: &[&str], template: bool) -> PveResource {
        PveResource::Qemu(PveQemuResource {
            cpu: 0.0,
            maxcpu: 1.0,
            disk: 0,
            maxdisk: 0,
            ha_state: None,
            id: format!("remote/r/guest/{vmid}"),
            lock: None,
            maxmem: 0,
            mem: 0,
            name: format!("vm{vmid}"),
            node: "node".into(),
            pool: String::new(),
            status: "running".into(),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            template,
            uptime: 0,
            vmid,
        })
    }

    fn lxc(vmid: u32, tags: &[&str], template: bool) -> PveResource {
        PveResource::Lxc(PveLxcResource {
            cpu: 0.0,
            maxcpu: 1.0,
            disk: 0,
            maxdisk: 0,
            ha_state: None,
            id: format!("remote/r/guest/{vmid}"),
            lock: None,
            maxmem: 0,
            mem: 0,
            name: format!("ct{vmid}"),
            node: "node".into(),
            pool: String::new(),
            status: "running".into(),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            template,
            uptime: 0,
            vmid,
        })
    }

    #[test]
    fn bulk_guest_selection() {
        let resources = || {
            vec![
                qemu(103, &["prod"], false),
                qemu(100, &["Prod"], false),
                lxc(101, &["prod"], false),
                lxc(105, &["ct-only"], false),
                qemu(102, &["production"], false),
                qemu(104, &["prod", "tpl-only"], true),
            ]
        };

        let tagged = select_tagged_guests("r", resources(), "prod", false, true).unwrap();
        assert_eq!(tagged.skipped_containers, 0);
        assert_eq!(
            tagged.guests.iter().map(vmid_of).collect::<Vec<_>>(),
            [100, 101, 103]
        );

        // hibernate omits containers and counts them
        let hib = select_tagged_guests("r", resources(), "prod", false, false).unwrap();
        assert_eq!(hib.skipped_containers, 1);
        assert_eq!(
            hib.guests.iter().map(vmid_of).collect::<Vec<_>>(),
            [100, 103]
        );

        let ct_only_err = match select_tagged_guests("r", resources(), "ct-only", false, false) {
            Ok(_) => panic!("expected container-only tag to fail for hibernate"),
            Err(err) => err,
        };
        assert_eq!(
            ct_only_err.to_string(),
            "only containers of remote 'r' have the tag 'ct-only', and hibernation applies to \
             virtual machines only"
        );

        // migration keeps templates like Proxmox VE does
        let tagged_with_tpl = select_tagged_guests("r", resources(), "prod", true, true).unwrap();
        assert_eq!(
            tagged_with_tpl
                .guests
                .iter()
                .map(vmid_of)
                .collect::<Vec<_>>(),
            [100, 101, 103, 104]
        );

        let tpl_tag = select_tagged_guests("r", resources(), "tpl-only", true, true).unwrap();
        assert_eq!(
            tpl_tag.guests.iter().map(vmid_of).collect::<Vec<_>>(),
            [104]
        );

        let err = match select_tagged_guests("r", resources(), "tpl-only", false, false) {
            Ok(_) => panic!("expected template-only tag to fail when templates excluded"),
            Err(err) => err,
        };
        assert_eq!(
            err.to_string(),
            "no guest of remote 'r' has the tag 'tpl-only'"
        );
    }

    #[test]
    fn bulk_wait_treats_forbidden_as_started() {
        assert!(matches!(
            classify_bulk_wait_result(Err(proxmox_client::Error::Api(
                http::StatusCode::FORBIDDEN,
                "missing Resource.Audit".into(),
            )))
            .unwrap(),
            BulkTaskOutcome::StartedWithoutAudit
        ));

        let finished: pve_api_types::TaskStatus = serde_json::from_value(serde_json::json!({
            "exitstatus": "OK",
            "id": "",
            "node": "n1",
            "pid": 1,
            "pstart": 1,
            "starttime": 1,
            "status": "stopped",
            "type": "bulkstart",
            "upid": "UPID:n1:00000001:00000001:00000001:bulkstart::root@pam:",
            "user": "root@pam"
        }))
        .unwrap();
        assert!(matches!(
            classify_bulk_wait_result(Ok(finished)).unwrap(),
            BulkTaskOutcome::Finished(_)
        ));

        assert!(
            classify_bulk_wait_result(Err(proxmox_client::Error::Api(
                http::StatusCode::INTERNAL_SERVER_ERROR,
                "boom".into(),
            )))
            .is_err()
        );
        assert!(classify_bulk_wait_result(Err(proxmox_client::Error::Unauthorized)).is_err());
    }
}
