use anyhow::{Context, Error};

use proxmox_access_control::CachedUserInfo;
use proxmox_router::{Permission, Router, RpcEnvironment, SubdirMap, list_subdirs_api_method};
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;

use pdm_api_types::pve::PVE_CONFIG_DIGEST_SCHEMA;
use pdm_api_types::{
    Authid, NODE_SCHEMA, NodePowerCommand, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY,
    PRIV_SYS_POWER_MANAGEMENT, remotes::REMOTE_ID_SCHEMA,
};
use pve_api_types::{NodeConfig, NodePower, StorageContent, UpdateNodeConfig};

use crate::api::pve::{sdn, storage};

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    ("apt", &crate::api::remotes::updates::APT_ROUTER),
    ("capabilities", &CAPABILITIES_ROUTER),
    (
        "config",
        &Router::new()
            .get(&API_METHOD_GET_CONFIG)
            .put(&API_METHOD_UPDATE_CONFIG)
    ),
    ("firewall", &super::firewall::NODE_FW_ROUTER),
    ("rrddata", &super::rrddata::NODE_RRD_ROUTER),
    ("network", &Router::new().get(&API_METHOD_GET_NETWORK)),
    (
        "termproxy",
        &Router::new().post(&crate::api::remotes::shell::API_METHOD_SHELL_TICKET)
    ),
    (
        "vncwebsocket",
        &Router::new().upgrade(&crate::api::remotes::shell::API_METHOD_SHELL_WEBSOCKET)
    ),
    ("sdn", &sdn::ROUTER),
    ("storage", &STORAGE_ROUTER),
    (
        "status",
        &Router::new()
            .get(&API_METHOD_GET_STATUS)
            .post(&API_METHOD_NODE_POWER_COMMAND)
    ),
    (
        "subscription",
        &Router::new().get(&API_METHOD_GET_SUBSCRIPTION)
    ),
]);

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}"], PRIV_RESOURCE_AUDIT, false),
    },
    returns: { type: NodeConfig },
)]
/// Get config for the node.
async fn get_config(remote: String, node: String) -> Result<NodeConfig, Error> {
    let client = super::connect_to_remote_by_id(&remote)?;
    let result = client.node_config(&node, None).await?;
    Ok(result)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
            description: {
                type: String,
                description: "The notes of the node, shown as Markdown.",
                max_length: 65536,
            },
            digest: {
                schema: PVE_CONFIG_DIGEST_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Change the notes of the node.
async fn update_config(
    remote: String,
    node: String,
    description: String,
    digest: Option<String>,
) -> Result<(), Error> {
    let client = super::connect_to_remote_for_node(&remote, &node)?;
    let params = UpdateNodeConfig {
        description: Some(description),
        digest,
        acme: None,
        acmedomain: Default::default(),
        ballooning_target: None,
        delete: None,
        location: None,
        startall_onboot_delay: None,
        wakeonlan: None,
    };
    client.set_node_config(&node, params).await?;
    Ok(())
}

const STORAGE_ROUTER: Router = Router::new()
    .get(&API_METHOD_GET_STORAGES)
    .match_all("storage", &storage::ROUTER);

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
            "interface-type": {
                type: pve_api_types::ListNetworksType,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}"], PRIV_RESOURCE_AUDIT, false),
    },
    returns: {
        type: Array,
        description: "A list of network interfaces of a PVE remote.",
        items: {
            type: pve_api_types::NetworkInterface,
        }
    }
)]
/// Get network interfaces from PVE node
async fn get_network(
    remote: String,
    node: String,
    interface_type: Option<pve_api_types::ListNetworksType>,
) -> Result<Vec<pve_api_types::NetworkInterface>, Error> {
    let client = super::connect_to_remote_by_id(&remote)?;
    let networks = client.list_networks(&node, interface_type).await?;
    Ok(networks)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
            content: {
                type: Array,
                description: "A list of contenttypes to filter for",
                items: {
                    type: StorageContent,
                },
                optional: true,
            },
            enabled: {
                type: bool,
                optional: true,
                description: "Only include enabled storages.",
            },
            format: {
                type: bool,
                optional: true,
                description: "Include format information.",
            },
            storage: {
                type: String,
                optional: true,
                description: "Only list status for specified storage.",
            },
            target: {
                type: String,
                optional: true,
                description: "If target is different to 'node', only list shared storages which are accessible by both.",
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}"], PRIV_RESOURCE_AUDIT, false),
        description: "if `target` is set, also requires PRIV_RESOURCE_AUDIT on /resource/{remote}/node/{target}"
    },
    returns: {
        type: Array,
        description: "A list of storages of a PVE remote.",
        items: {
            type: pve_api_types::StorageInfo
        }
    }
)]
/// Get status for all datastores
#[allow(clippy::too_many_arguments)]
async fn get_storages(
    remote: String,
    node: String,
    content: Option<Vec<StorageContent>>,
    enabled: Option<bool>,
    format: Option<bool>,
    storage: Option<String>,
    target: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<pve_api_types::StorageInfo>, Error> {
    if let Some(target) = &target {
        let auth_id: Authid = rpcenv
            .get_auth_id()
            .context("no authid available")?
            .parse()?;
        CachedUserInfo::new()?.check_privs(
            &auth_id,
            &["resource", &remote, "node", target],
            PRIV_RESOURCE_AUDIT,
            false,
        )?;
    }

    let client = super::connect_to_remote_by_id(&remote)?;
    let list = client
        .list_storages(&node, content, enabled, format, storage, target)
        .await?;
    Ok(list)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}"], PRIV_RESOURCE_AUDIT, false),
    },
    returns: { type: pve_api_types::NodeStatus },
)]
/// Get status for the node
async fn get_status(remote: String, node: String) -> Result<pve_api_types::NodeStatus, Error> {
    let client = super::connect_to_remote_by_id(&remote)?;
    let result = client.node_status(&node).await?;
    Ok(result)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
            command: { type: NodePowerCommand },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}"], PRIV_SYS_POWER_MANAGEMENT, false),
    },
)]
/// Reboot or shut down the node. There is no task to follow, the node runs the command shortly
/// after answering. Proxmox VE shuts down the guests on the node first, and handles guests managed
/// by HA according to the HA shutdown policy.
async fn node_power_command(
    remote: String,
    node: String,
    command: NodePowerCommand,
) -> Result<(), Error> {
    let command = match command {
        NodePowerCommand::Reboot => pve_api_types::NodePowerCommand::Reboot,
        NodePowerCommand::Shutdown => pve_api_types::NodePowerCommand::Shutdown,
    };
    let client = super::connect_to_remote_for_node(&remote, &node)?;
    client
        .node_power_command(&node, NodePower { command })
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}"], PRIV_RESOURCE_AUDIT, false),
    },
    returns: { type: pve_api_types::NodeSubscriptionInfo },
)]
/// Get subscription for the node
async fn get_subscription(
    remote: String,
    node: String,
) -> Result<pve_api_types::NodeSubscriptionInfo, Error> {
    let client = super::connect_to_remote_by_id(&remote)?;
    let result = client.get_subscription(&node).await?;
    Ok(result)
}

const CAPABILITIES_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(CAPABILITIES_SUBDIRS))
    .subdirs(CAPABILITIES_SUBDIRS);

const CAPABILITIES_SUBDIRS: SubdirMap = &[("qemu", &QEMU_CAPABILITIES_ROUTER)];

const QEMU_CAPABILITIES_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(QEMU_CAPABILITIES_SUBDIRS))
    .subdirs(QEMU_CAPABILITIES_SUBDIRS);

const QEMU_CAPABILITIES_SUBDIRS: SubdirMap =
    &[("cpu", &Router::new().get(&API_METHOD_QEMU_CPU_CAPABILITIES))];

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
            arch: {
                type: pve_api_types::ClusterResourceHostArch,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}"], PRIV_RESOURCE_AUDIT, false),
    },
    returns: {
        type: Array,
        description: "A list of QEMU CPU models supported by the node.",
        items: {
            type: pve_api_types::QemuCpuModel,
        }
    }
)]
/// List all custom and default QEMU CPU models available on a node.
async fn qemu_cpu_capabilities(
    remote: String,
    node: String,
    arch: Option<pve_api_types::ClusterResourceHostArch>,
) -> Result<Vec<pve_api_types::QemuCpuModel>, Error> {
    let client = super::connect_to_remote_for_node(&remote, &node)?;
    client
        .qemu_cpu_capabilities(&node, arch)
        .await
        .map_err(Into::into)
}
