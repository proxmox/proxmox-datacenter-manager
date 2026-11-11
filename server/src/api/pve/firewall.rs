use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Error;

use crate::acl::{Access, ReadScope};
use proxmox_router::{Permission, Router, RpcEnvironment, SubdirMap, list_subdirs_api_method};
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;
use pve_api_types::{ClusterResource, ClusterResourceKind, ClusterResourceType};

use pdm_api_types::firewall::{
    FirewallStatus, GuestFirewallStatus, GuestKind, NodeFirewallStatus, RemoteFirewallStatus,
    RuleStat,
};
use pdm_api_types::folders::FOLDER_PATH_SCHEMA;
use pdm_api_types::remotes::{REMOTE_ID_SCHEMA, Remote};
use pdm_api_types::{NODE_SCHEMA, VMID_SCHEMA};
use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY};

use super::{connect_to_remote_by_id, guest_target};
use crate::api::remotes::RemoteIterator;
use crate::connection::PveClient;
use crate::context::PdmApplication;
use crate::parallel_fetcher::{ParallelFetcher, ParallelFetcherArgs};

// top-level firewall routers
pub const PVE_FW_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(PVE_FW_SUBDIRS))
    .subdirs(PVE_FW_SUBDIRS);

pub const CLUSTER_FW_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(CLUSTER_FW_SUBDIRS))
    .subdirs(CLUSTER_FW_SUBDIRS);

pub const NODE_FW_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(NODE_FW_SUBDIRS))
    .subdirs(NODE_FW_SUBDIRS);

pub const LXC_FW_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(LXC_FW_SUBDIRS))
    .subdirs(LXC_FW_SUBDIRS);
pub const QEMU_FW_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(QEMU_FW_SUBDIRS))
    .subdirs(QEMU_FW_SUBDIRS);

// pve
#[sortable]
const PVE_FW_SUBDIRS: SubdirMap = &sorted!([("status", &PVE_STATUS_ROUTER),]);

// cluster
#[sortable]
const CLUSTER_FW_SUBDIRS: SubdirMap = &sorted!([
    ("options", &CLUSTER_OPTIONS_ROUTER),
    ("rules", &CLUSTER_RULES_ROUTER),
    ("status", &CLUSTER_STATUS_ROUTER),
]);

// node
#[sortable]
const NODE_FW_SUBDIRS: SubdirMap = &sorted!([
    ("options", &NODE_OPTIONS_ROUTER),
    ("rules", &NODE_RULES_ROUTER),
    ("status", &NODE_STATUS_ROUTER),
]);

// guest
#[sortable]
const LXC_FW_SUBDIRS: SubdirMap = &sorted!([
    ("options", &LXC_OPTIONS_ROUTER),
    ("rules", &LXC_RULES_ROUTER),
]);
#[sortable]
const QEMU_FW_SUBDIRS: SubdirMap = &sorted!([
    ("options", &QEMU_OPTIONS_ROUTER),
    ("rules", &QEMU_RULES_ROUTER),
]);

// /options
const CLUSTER_OPTIONS_ROUTER: Router = Router::new()
    .get(&API_METHOD_CLUSTER_FIREWALL_OPTIONS)
    .put(&API_METHOD_UPDATE_CLUSTER_FIREWALL_OPTIONS);

const NODE_OPTIONS_ROUTER: Router = Router::new()
    .get(&API_METHOD_NODE_FIREWALL_OPTIONS)
    .put(&API_METHOD_UPDATE_NODE_FIREWALL_OPTIONS);

const LXC_OPTIONS_ROUTER: Router = Router::new()
    .get(&API_METHOD_LXC_FIREWALL_OPTIONS)
    .put(&API_METHOD_UPDATE_LXC_FIREWALL_OPTIONS);
const QEMU_OPTIONS_ROUTER: Router = Router::new()
    .get(&API_METHOD_QEMU_FIREWALL_OPTIONS)
    .put(&API_METHOD_UPDATE_QEMU_FIREWALL_OPTIONS);

// /rules
const CLUSTER_RULES_ROUTER: Router = Router::new().get(&API_METHOD_CLUSTER_FIREWALL_RULES);
const NODE_RULES_ROUTER: Router = Router::new().get(&API_METHOD_NODE_FIREWALL_RULES);
const LXC_RULES_ROUTER: Router = Router::new().get(&API_METHOD_LXC_FIREWALL_RULES);
const QEMU_RULES_ROUTER: Router = Router::new().get(&API_METHOD_QEMU_FIREWALL_RULES);

// /status
const PVE_STATUS_ROUTER: Router = Router::new().get(&API_METHOD_PVE_FIREWALL_STATUS);
const CLUSTER_STATUS_ROUTER: Router = Router::new().get(&API_METHOD_CLUSTER_FIREWALL_STATUS);
const NODE_STATUS_ROUTER: Router = Router::new().get(&API_METHOD_NODE_FIREWALL_STATUS);

#[derive(Clone)]
struct FirewallFetchContext {
    access: Access,
    guests: Arc<Vec<ClusterResource>>,
}

#[derive(Clone, Debug)]
struct ClusterFirewallData {
    status: Option<FirewallStatus>,
    guests: Vec<ClusterResource>,
}

async fn fetch_cluster_firewall_data(
    args: ParallelFetcherArgs<()>,
) -> Result<ClusterFirewallData, Error> {
    let pve = args
        .pdm_application()
        .client_factory()
        .make_pve_client(args.remote())?;

    let guests = match pve.cluster_resources(Some(ClusterResourceKind::Vm)).await {
        Ok(guests) => guests,
        Err(_) => {
            return Ok(ClusterFirewallData {
                status: None,
                guests: vec![],
            });
        }
    };

    let options_response = pve.cluster_firewall_options();
    let rules_response = pve.list_cluster_firewall_rules();

    let enabled = options_response
        .await
        .map(|opts| opts.enable.is_some_and(|e| e != 0));
    let rules = rules_response.await.map(|rules| {
        let all = rules.len();
        let active = rules.iter().filter(|r| r.enable == Some(1)).count();
        RuleStat { all, active }
    });

    let status = match (enabled, rules) {
        (Ok(enabled), Ok(rules)) => Some(FirewallStatus { enabled, rules }),
        _ => None,
    };

    Ok(ClusterFirewallData { status, guests })
}

async fn load_guests_firewall_status(
    pve: Arc<PveClient>,
    node: String,
    guests: &[ClusterResource],
    remote: &str,
    access: &Access,
) -> Vec<GuestFirewallStatus> {
    let mut result = vec![];

    let guests: Vec<(u32, String, GuestKind)> = guests
        .iter()
        .filter(|g| g.node.as_ref() == Some(&node))
        .filter_map(|g| {
            let vmid = g.vmid?;
            if !access.may_audit(&["resource", remote, "guest", &vmid.to_string()]) {
                return None;
            }
            let name = g.name.clone().unwrap_or_default();
            match g.ty {
                ClusterResourceType::Lxc => Some((vmid, name, GuestKind::Lxc)),
                ClusterResourceType::Qemu => Some((vmid, name, GuestKind::Qemu)),
                _ => None,
            }
        })
        .collect();

    for (vmid, name, kind) in guests {
        let options_response = match kind {
            GuestKind::Lxc => pve.lxc_firewall_options(&node, vmid),
            GuestKind::Qemu => pve.qemu_firewall_options(&node, vmid),
        };
        let rules_response = match kind {
            GuestKind::Lxc => pve.list_lxc_firewall_rules(&node, vmid),
            GuestKind::Qemu => pve.list_qemu_firewall_rules(&node, vmid),
        };

        let enabled = options_response
            .await
            .map(|opts| opts.enable.unwrap_or_default());
        let rules = rules_response.await.map(|rules| {
            let all = rules.len();
            let active = rules.iter().filter(|r| r.enable == Some(1)).count();
            RuleStat { all, active }
        });

        let status = match (enabled, rules) {
            (Ok(enabled), Ok(rules)) => Some(FirewallStatus { enabled, rules }),
            _ => None,
        };

        result.push(GuestFirewallStatus {
            vmid,
            name,
            status,
            kind,
        });
    }
    result
}

async fn load_node_firewall_status(pve: &PveClient, node: &str) -> Option<FirewallStatus> {
    let options_response = pve.node_firewall_options(node);
    let rules_response = pve.list_node_firewall_rules(node);

    // PVE enables the host firewall unless the node options disable it explicitly.
    let enabled = options_response
        .await
        .map(|opts| opts.enable.unwrap_or(true));
    let rules = rules_response.await.map(|rules| {
        let all = rules.len();
        let active = rules.iter().filter(|r| r.enable == Some(1)).count();
        RuleStat { all, active }
    });

    match (enabled, rules) {
        (Ok(enabled), Ok(rules)) => Some(FirewallStatus { enabled, rules }),
        _ => None,
    }
}

async fn fetch_node_firewall_status(
    args: ParallelFetcherArgs<FirewallFetchContext>,
) -> Result<Option<NodeFirewallStatus>, Error> {
    let access = &args.context().access;
    if !access.may_audit(&["resource", &args.remote().id, "node", args.node()]) {
        return Ok(None);
    }
    let pve = args
        .pdm_application()
        .client_factory()
        .make_pve_client(args.remote())?;

    let status = load_node_firewall_status(pve.as_ref(), args.node()).await;

    let guests_status = load_guests_firewall_status(
        pve,
        args.node().to_string(),
        &args.context().guests,
        &args.remote().id,
        access,
    )
    .await;

    Ok(Some(NodeFirewallStatus {
        node: args.node().to_string(),
        status,
        guests: guests_status,
    }))
}

#[api(
    input: {
        properties: {
            folder: {
                schema: FOLDER_PATH_SCHEMA,
                optional: true,
            },
        },
    },
    returns: {
        type: Array,
        description: "Get firewall status of remotes",
        items: { type: RemoteFirewallStatus },
    },
    access: {
        permission: &Permission::Anybody,
        description: "A user needs `Resource.Audit` privileges on /resource/{remote}."
    },
)]
/// Get firewall status of all PVE remotes.
pub async fn pve_firewall_status(
    folder: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<RemoteFirewallStatus>, Error> {
    let scope = ReadScope::resolve(rpcenv, &app, None, folder.as_deref())?;
    let pve_remotes: Vec<Remote> = RemoteIterator::from_placement(scope.access().placement()?)?
        .remote_type(pdm_api_types::remotes::RemoteType::Pve)
        .into_remotes()
        .filter(|remote| scope.lists_remote(&remote.id))
        .collect();

    if pve_remotes.is_empty() {
        return Ok(vec![]);
    }

    // 1: fetch cluster-level data (status + guests)
    let cluster_fetcher = ParallelFetcher::new(app.clone(), ());
    let cluster_results = cluster_fetcher
        .do_for_all_remotes(pve_remotes.iter().cloned(), fetch_cluster_firewall_data)
        .await;

    // 2: build context with guests for each remote and fetch node-level data
    let mut guests_per_remote = HashMap::new();
    for remote_response in &cluster_results {
        let remote_id = remote_response.remote().to_string();
        if let Ok(node_result) = remote_response.data() {
            guests_per_remote.insert(remote_id, Arc::new(node_result.guests.clone()));
        }
    }

    let context = FirewallFetchContext {
        access: scope.access().clone(),
        guests: Arc::new(vec![]),
    };

    let node_fetcher = ParallelFetcher::new(app, context);
    let node_results = node_fetcher
        .do_for_all_remote_nodes(pve_remotes.iter().cloned(), move |mut args| {
            if let Some(guests) = guests_per_remote.get(&args.remote().id) {
                args.context_mut().guests = guests.clone();
            }
            fetch_node_firewall_status(args)
        })
        .await;

    // 3: combine results
    let mut result = Vec::new();
    for remote in &pve_remotes {
        let mut cluster_status = cluster_results
            .get_remote_response(&remote.id)
            .and_then(|r| r.data().ok())
            .and_then(|n| n.status.clone());

        let node_fetch_result = node_results.get_remote_response(&remote.id);

        let nodes = node_fetch_result
            .and_then(|r| r.nodes().ok())
            .map(|r| r.iter().filter_map(|n| n.data().ok()?.clone()).collect())
            .unwrap_or_default();

        if node_fetch_result.and_then(|r| r.nodes().err()).is_some() {
            cluster_status = None;
        }

        result.push(RemoteFirewallStatus {
            remote: remote.id.clone(),
            status: cluster_status,
            nodes,
        });
    }

    Ok(result)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        },
    },
    returns: { type: pve_api_types::ClusterFirewallOptions },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get cluster firewall options.
pub async fn cluster_firewall_options(
    remote: String,
    _rpcenv: &mut dyn RpcEnvironment,
) -> Result<pve_api_types::ClusterFirewallOptions, Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    Ok(pve.cluster_firewall_options().await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        },
    },
    returns: {
        type: RemoteFirewallStatus,
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get firewall status of a specific remote.
pub async fn cluster_firewall_status(
    remote: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<RemoteFirewallStatus, Error> {
    let access = Access::new(rpcenv, &app)?;
    access.check_audit(&["resource", &remote])?;
    let remote_obj = super::get_remote(access.remotes()?, &remote)?.clone();
    crate::connection::ensure_remote_enabled(&remote_obj)?;

    // 1: fetch cluster-level data (status + guests)
    let cluster_fetcher = ParallelFetcher::new(app.clone(), ());
    let cluster_results = cluster_fetcher
        .do_for_all_remotes(
            std::iter::once(remote_obj.clone()),
            fetch_cluster_firewall_data,
        )
        .await;

    let cluster_data = cluster_results
        .get_remote_response(&remote)
        .and_then(|r| r.data().ok());

    let (cluster_status, guests) = match cluster_data {
        Some(data) => (data.status.clone(), data.guests.clone()),
        None => {
            return Ok(RemoteFirewallStatus {
                remote,
                status: None,
                nodes: vec![],
            });
        }
    };

    // 2: fetch node-level data
    let context = FirewallFetchContext {
        access,
        guests: Arc::new(guests),
    };

    let node_fetcher = ParallelFetcher::new(app, context);
    let node_results = node_fetcher
        .do_for_all_remote_nodes(std::iter::once(remote_obj), fetch_node_firewall_status)
        .await;

    // 3: collect node results
    let node_fetch_result = node_results.get_remote_response(&remote);

    let nodes = node_fetch_result
        .and_then(|r| r.nodes().ok())
        .map(|r| r.iter().filter_map(|n| n.data().ok()?.clone()).collect())
        .unwrap_or_default();

    let final_status = if node_fetch_result.and_then(|r| r.nodes().err()).is_some() {
        None
    } else {
        cluster_status
    };

    Ok(RemoteFirewallStatus {
        remote,
        status: final_status,
        nodes,
    })
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
            },
        },
    },
    returns: { type: pve_api_types::NodeFirewallOptions },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get nodes firewall options.
pub async fn node_firewall_options(
    remote: String,
    node: String,
    _rpcenv: &mut dyn RpcEnvironment,
) -> Result<pve_api_types::NodeFirewallOptions, Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    Ok(pve.node_firewall_options(&node).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
        },
    },
    returns: {
        type: NodeFirewallStatus,
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get firewall status of a specific node.
pub async fn node_firewall_status(
    remote: String,
    node: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<NodeFirewallStatus, Error> {
    let access = Access::new(rpcenv, &app)?;
    access.check_audit(&["resource", &remote])?;
    access.check_audit(&["resource", &remote, "node", &node])?;
    let pve = super::connect_to_remote(access.remotes()?, &remote)?;

    let guests = pve.cluster_resources(Some(ClusterResourceKind::Vm)).await?;

    let status = load_node_firewall_status(pve.as_ref(), &node).await;

    let guests_status =
        load_guests_firewall_status(pve, node.clone(), &guests, &remote, &access).await;

    Ok(NodeFirewallStatus {
        node,
        status,
        guests: guests_status,
    })
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        },
    },
    returns: {
        type: Array,
        description: "List cluster firewall rules.",
        items: { type: pve_api_types::ListFirewallRules },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get cluster firewall rules.
pub async fn cluster_firewall_rules(
    remote: String,
    _rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<pve_api_types::ListFirewallRules>, Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    Ok(pve.list_cluster_firewall_rules().await?)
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
        },
    },
    returns: { type: pve_api_types::GuestFirewallOptions },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get LXC firewall options.
pub async fn lxc_firewall_options(
    remote: String,
    node: Option<String>,
    vmid: u32,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<pve_api_types::GuestFirewallOptions, Error> {
    let (pve, node) = guest_target(rpcenv, &remote, node, vmid, PRIV_RESOURCE_AUDIT).await?;
    Ok(pve.lxc_firewall_options(&node, vmid).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            update: {
                type: pve_api_types::UpdateClusterFirewallOptions,
                flatten: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Update cluster firewall configuration
pub async fn update_cluster_firewall_options(
    remote: String,
    update: pve_api_types::UpdateClusterFirewallOptions,
    _rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    Ok(pve.set_cluster_firewall_options(update).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
            },
            update: {
                type: pve_api_types::UpdateNodeFirewallOptions,
                flatten: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Update a nodes firewall configuration
pub async fn update_node_firewall_options(
    remote: String,
    node: String,
    update: pve_api_types::UpdateNodeFirewallOptions,
    _rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    Ok(pve.set_node_firewall_options(&node, update).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
            },
        },
    },
    returns: {
        type: Array,
        description: "List node firewall rules.",
        items: { type: pve_api_types::ListFirewallRules },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get node firewall rules.
pub async fn node_firewall_rules(
    remote: String,
    node: String,
    _rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<pve_api_types::ListFirewallRules>, Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    Ok(pve.list_node_firewall_rules(&node).await?)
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
        },
    },
    returns: { type: pve_api_types::GuestFirewallOptions },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get QEMU firewall options.
pub async fn qemu_firewall_options(
    remote: String,
    node: Option<String>,
    vmid: u32,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<pve_api_types::GuestFirewallOptions, Error> {
    let (pve, node) = guest_target(rpcenv, &remote, node, vmid, PRIV_RESOURCE_AUDIT).await?;
    Ok(pve.qemu_firewall_options(&node, vmid).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA, },
            update: {
                type: pve_api_types::UpdateGuestFirewallOptions,
                flatten: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Update LXC firewall options
pub async fn update_lxc_firewall_options(
    remote: String,
    node: Option<String>,
    vmid: u32,
    update: pve_api_types::UpdateGuestFirewallOptions,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let (pve, node) = guest_target(rpcenv, &remote, node, vmid, PRIV_RESOURCE_MODIFY).await?;
    Ok(pve.set_lxc_firewall_options(&node, vmid, update).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA, },
            update: {
                type: pve_api_types::UpdateGuestFirewallOptions,
                flatten: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Update QEMU firewall options
pub async fn update_qemu_firewall_options(
    remote: String,
    node: Option<String>,
    vmid: u32,
    update: pve_api_types::UpdateGuestFirewallOptions,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let (pve, node) = guest_target(rpcenv, &remote, node, vmid, PRIV_RESOURCE_MODIFY).await?;
    Ok(pve.set_qemu_firewall_options(&node, vmid, update).await?)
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
        },
    },
    returns: {
        type: Array,
        description: "List LXC firewall rules.",
        items: { type: pve_api_types::ListFirewallRules },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get LXC firewall rules.
pub async fn lxc_firewall_rules(
    remote: String,
    node: Option<String>,
    vmid: u32,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<pve_api_types::ListFirewallRules>, Error> {
    let (pve, node) = guest_target(rpcenv, &remote, node, vmid, PRIV_RESOURCE_AUDIT).await?;
    Ok(pve.list_lxc_firewall_rules(&node, vmid).await?)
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
        },
    },
    returns: {
        type: Array,
        description: "List QEMU firewall rules.",
        items: { type: pve_api_types::ListFirewallRules },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get QEMU firewall rules.
pub async fn qemu_firewall_rules(
    remote: String,
    node: Option<String>,
    vmid: u32,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<pve_api_types::ListFirewallRules>, Error> {
    let (pve, node) = guest_target(rpcenv, &remote, node, vmid, PRIV_RESOURCE_AUDIT).await?;
    Ok(pve.list_qemu_firewall_rules(&node, vmid).await?)
}
