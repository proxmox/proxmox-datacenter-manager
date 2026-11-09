//! Manage PVE instances.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;

use anyhow::{Error, bail, format_err};
use futures::StreamExt;

use proxmox_product_config::ApiLockGuard;
use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, http_err, list_subdirs_api_method,
};
use proxmox_schema::api;
use proxmox_schema::property_string::PropertyString;
use proxmox_section_config::typed::SectionConfigData;
use proxmox_sortable_macro::sortable;

use pdm_api_types::remote_updates::RemoteUpdateSummary;
use pdm_api_types::remotes::{
    NodeUrl, REMOTE_ID_SCHEMA, Remote, RemoteListEntry, RemoteType, TlsProbeOutcome,
};
use pdm_api_types::resource::{GuestType, PveResource};
use pdm_api_types::{
    Authid, CERT_FINGERPRINT_SHA256_SCHEMA, HOST_OPTIONAL_PORT_FORMAT, PRIV_RESOURCE_AUDIT,
    PRIV_RESOURCE_DELETE, PRIV_RESOURCE_MODIFY, PRIV_SYS_MODIFY, RemoteUpid,
};

use pve_api_types::ClusterNodeIndexResponseStatus;
use pve_api_types::ClusterOptionsUserTagAccessUserAllow as UserAllow;
use pve_api_types::PveUpid;
use pve_api_types::{ClusterNodeStatus, ClusterNodeStatusType};
use pve_api_types::{ClusterOptions, ClusterResource, ListRealm};
use pve_api_types::{ClusterResourceKind, ClusterResourceType};

use super::resources::{map_pve_lxc, map_pve_node, map_pve_qemu, map_pve_storage};

use crate::acl::Access;
use crate::api::remotes::RemoteIterator;
use crate::connection::PveClient;
use crate::connection::{self, probe_tls_connection};
use crate::context::{PdmApplication, pdm_application};
use crate::parallel_fetcher::DEFAULT_MAX_CONNECTIONS_PER_REMOTE;
use crate::remote_tasks;
use crate::remote_tasks::task_cache::MigrationTarget;
use crate::remote_updates::get_available_updates_for_remote;

mod bulk_action;
mod firewall;
mod lxc;
mod node;
mod qemu;
mod rrddata;
mod sdn;
mod storage;
pub mod tasks;

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    ("remotes", &REMOTES_ROUTER),
    ("firewall", &firewall::PVE_FW_ROUTER),
    ("probe-tls", &Router::new().post(&API_METHOD_PROBE_TLS)),
    ("scan", &Router::new().post(&API_METHOD_SCAN_REMOTE_PVE)),
    (
        "realms",
        &Router::new().get(&API_METHOD_LIST_REALM_REMOTE_PVE)
    )
]);

pub const REMOTES_ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_REMOTES)
    .match_all("remote", &MAIN_ROUTER);

const MAIN_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(REMOTE_SUBDIRS))
    .subdirs(REMOTE_SUBDIRS);

#[sortable]
const REMOTE_SUBDIRS: SubdirMap = &sorted!([
    ("bulk-action", &bulk_action::ROUTER),
    ("lxc", &lxc::ROUTER),
    ("firewall", &firewall::CLUSTER_FW_ROUTER),
    ("nodes", &NODES_ROUTER),
    ("options", &OPTIONS_ROUTER),
    ("qemu", &qemu::ROUTER),
    ("resources", &RESOURCES_ROUTER),
    ("cluster-nextid", &NEXTID_ROUTER),
    ("cluster-status", &STATUS_ROUTER),
    ("tasks", &tasks::ROUTER),
    ("updates", &Router::new().get(&API_METHOD_GET_UPDATES)),
]);

const NODES_ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_NODES)
    .match_all("node", &node::ROUTER);

const RESOURCES_ROUTER: Router = Router::new().get(&API_METHOD_CLUSTER_RESOURCES);

const STATUS_ROUTER: Router = Router::new().get(&API_METHOD_CLUSTER_STATUS);

const NEXTID_ROUTER: Router = Router::new().get(&API_METHOD_CLUSTER_NEXTID);

const OPTIONS_ROUTER: Router = Router::new().get(&API_METHOD_GET_OPTIONS);

// converts a remote + PveUpid into a RemoteUpid and starts tracking it
pub async fn new_remote_upid(remote: String, upid: PveUpid) -> Result<RemoteUpid, Error> {
    remote_tasks::track_running_pve_task(remote, upid, None).await
}

/// Like [`new_remote_upid`], but also remember where the migration of the task goes.
pub async fn new_migration_upid(
    remote: String,
    upid: PveUpid,
    target: MigrationTarget,
) -> Result<RemoteUpid, Error> {
    remote_tasks::track_running_pve_task(remote, upid, Some(target)).await
}

pub(crate) fn get_remote<'a>(
    config: &'a SectionConfigData<Remote>,
    id: &str,
) -> Result<&'a Remote, Error> {
    let remote = super::remotes::get_remote(config, id)?;
    if remote.ty != RemoteType::Pve {
        bail!("remote {id:?} is not a pve remote");
    }
    Ok(remote)
}

pub(crate) fn get_remote_for_node<'a>(
    config: &'a SectionConfigData<Remote>,
    id: &str,
    node: &str,
) -> Result<&'a Remote, Error> {
    let remote = get_remote(config, id)?;
    super::remotes::get_remote_for_node(config, &remote.id, node)
}

pub async fn connect_or_login(remote: &Remote) -> Result<Arc<PveClient>, Error> {
    connection::make_pve_client_and_login(remote).await
}

pub fn connect(remote: &Remote) -> Result<Arc<PveClient>, Error> {
    connection::make_pve_client(remote)
}

fn connect_to_remote(
    config: &SectionConfigData<Remote>,
    id: &str,
) -> Result<Arc<PveClient>, Error> {
    connect(get_remote(config, id)?)
}

/// A guest addressed by an API call. Without a node, the call discovers it on the remote.
struct GuestRef<'a> {
    remote: &'a str,
    node: Option<String>,
    vmid: u32,
}

impl GuestRef<'_> {
    fn check(&self, access: &Access, privilege: u64) -> Result<(), Error> {
        access.check(
            &["resource", self.remote, "guest", &self.vmid.to_string()],
            privilege,
        )
    }
}

/// A PVE remote and its client for a call that first discovers state on the remote. A discovery
/// result may only be acted upon after [`Self::recheck`] with the check that authorized the call.
struct GuestDispatch<A, T> {
    remote: Remote,
    client: Arc<PveClient>,
    authorize: A,
    /// The privileges of the last check.
    access: Access,
    /// The result of the last check.
    checked: T,
}

impl<A, T> GuestDispatch<A, T>
where
    A: Fn(&Access) -> Result<T, Error>,
{
    fn connect(access: &Access, remote: &str, authorize: A) -> Result<Self, Error> {
        let checked = authorize(access)?;
        let remote = get_remote(access.remotes()?, remote)?.clone();
        let client = connect(&remote)?;
        Ok(Self {
            remote,
            client,
            authorize,
            access: access.clone(),
            checked,
        })
    }

    fn recheck(&mut self, lock: Option<&ApiLockGuard>) -> Result<(), Error> {
        let caller = self.access.auth_id();
        (self.access, self.checked) =
            super::remotes::recheck_dispatch(&self.remote, caller, lock, &self.authorize)?;
        Ok(())
    }

    /// Await a discovery made with the client and return its result only once rechecked.
    async fn discover<D>(&mut self, discovery: impl Future<Output = D>) -> Result<D, Error> {
        let result = discovery.await;
        self.recheck(None)?;
        Ok(result)
    }

    /// Connect for a call on `guest` and find its node unless the caller named it.
    async fn locate(
        access: &Access,
        guest: &GuestRef<'_>,
        authorize: A,
    ) -> Result<(Self, String), Error> {
        let mut dispatch = Self::connect(access, guest.remote, authorize)?;
        let node = match &guest.node {
            Some(node) => node.clone(),
            None => {
                let client = Arc::clone(&dispatch.client);
                let discovery = find_node_for_vm(None, guest.vmid, &*client);
                dispatch.discover(discovery).await??
            }
        };
        Ok((dispatch, node))
    }
}

/// Load remote config, look up a PVE remote by id and connect.
pub fn connect_to_remote_by_id(id: &str) -> Result<Arc<PveClient>, Error> {
    let (remotes, _) = pdm_config::remotes::config()?;
    connect_to_remote(&remotes, id)
}

/// Load remote config, look up a PVE remote by id for a call on `node`, refusing node aliases,
/// and connect.
pub(crate) fn connect_to_remote_for_node(id: &str, node: &str) -> Result<Arc<PveClient>, Error> {
    let (remotes, _) = pdm_config::remotes::config()?;
    connect(get_remote_for_node(&remotes, id, node)?)
}

#[api(
    returns: {
        type: Array,
        description: "List of PVE remotes",
        items: {
            type: RemoteListEntry,
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Only remotes on which the user has `Resource.Audit` are listed.",
    },
)]
/// Return the list of PVE remotes
fn list_remotes(
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<RemoteListEntry>, Error> {
    let access = Access::new(rpcenv, &app)?;

    Ok(RemoteIterator::from_placement(access.placement()?)?
        .remote_type(RemoteType::Pve)
        .any_privs(&access, PRIV_RESOURCE_AUDIT)
        .into_names()
        .map(|name| RemoteListEntry { remote: name })
        .collect())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        },
    },
    returns: {
        type: Array,
        description: "List of basic PVE node information",
        items: { type: pve_api_types::ClusterNodeIndexResponse },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// List the nodes of a remote.
pub async fn list_nodes(
    remote: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<pve_api_types::ClusterNodeIndexResponse>, Error> {
    let access = Access::new(rpcenv, &app)?;
    access.check_audit(&["resource", &remote])?;
    let mut nodes = connect_to_remote(access.remotes()?, &remote)?
        .list_nodes()
        .await?;
    nodes.retain(|n| access.may_audit(&["resource", &remote, "node", &n.node]));
    Ok(nodes)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            kind: {
                type: ClusterResourceKind,
                optional: true,
            },
        },
    },
    returns: {
        type: Array,
        description: "List all the resources in a PVE cluster.",
        items: { type: PveResource },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Returns only resources on which the caller has Resource.Audit.",
    },
)]
/// Query the cluster's resources.
pub async fn cluster_resources(
    remote: String,
    kind: Option<ClusterResourceKind>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<PveResource>, Error> {
    let access = Access::new(rpcenv, &app)?;
    let path = ["resource", remote.as_str()];
    let remote_visible = access.may_audit(&path);
    if !remote_visible && !access.may_audit_below(&path)? {
        http_bail!(FORBIDDEN, "no audited resources on '{remote}'");
    }

    let query = async {
        Ok::<_, Error>(
            connect_to_remote(access.remotes()?, &remote)?
                .cluster_resources(kind)
                .await?,
        )
    };
    let rows = match query.await {
        Ok(rows) => rows,
        Err(err) if remote_visible => return Err(err),
        Err(_) => http_bail!(BAD_GATEWAY, "cannot query cluster resources"),
    };
    Ok(rows
        .into_iter()
        .filter_map(|r| map_pve_resource(&remote, r))
        .filter(|r| access.may_audit_resource(&remote, r))
        .collect())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            "target-endpoint": {
                type: String,
                optional: true,
                description: "The target endpoint to use for the connection.",
            },
        },
    },
    returns: {
        type: Array,
        description: "Get all nodes Cluster Status",
        items: { type: ClusterNodeStatus },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Query the cluster nodes status.
pub async fn cluster_status(
    remote: String,
    target_endpoint: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<ClusterNodeStatus>, Error> {
    let access = Access::new(rpcenv, &app)?;
    access.check_audit(&["resource", &remote])?;
    let remote = get_remote(access.remotes()?, &remote)?;
    // without a target endpoint, any endpoint of the remote can answer, so a lost node does not
    // keep the status from being read
    let client = match target_endpoint.as_deref() {
        Some(endpoint) => connection::make_pve_client_with_endpoint(remote, Some(endpoint))?,
        None => connection::make_pve_client(remote)?,
    };
    let mut status = client.cluster_status().await?;
    status.retain(|row| {
        row.ty != ClusterNodeStatusType::Node
            || access.may_audit(&["resource", &remote.id, "node", &row.name])
    });
    Ok(status)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            "target-endpoint": {
                type: String,
                optional: true,
                description: "The target endpoint to use for the connection.",
            },
        },
    },
    returns: {
        type: Integer,
        description: "The next free VMID.",
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get the next free VMID on the (target) cluster, e.g. to prefill a migration target VMID.
pub async fn cluster_nextid(remote: String, target_endpoint: Option<String>) -> Result<u32, Error> {
    let (remotes, _) = pdm_config::remotes::config()?;
    let remote = get_remote(&remotes, &remote)?;
    let client = connection::make_pve_client_with_endpoint(remote, target_endpoint.as_deref())?;
    // VmId deserializes tolerantly from PVE's integer or its string-wrapped form.
    Ok(client.cluster_nextid(None).await?.into())
}

fn map_pve_resource(remote: &str, resource: pve_api_types::ClusterResource) -> Option<PveResource> {
    match resource.ty {
        ClusterResourceType::Node => map_pve_node(remote, resource).map(PveResource::Node),
        ClusterResourceType::Lxc => map_pve_lxc(remote, resource).map(PveResource::Lxc),
        ClusterResourceType::Qemu => map_pve_qemu(remote, resource).map(PveResource::Qemu),
        ClusterResourceType::Storage => map_pve_storage(remote, resource).map(PveResource::Storage),
        _ => None,
    }
}

/// Select a target node for cross-cluster migration, preferring nodes known to be reachable.
///
/// When `target_endpoint` is `Some`, the specific node is looked up. When `None`, nodes are checked
/// against the reachability cache and the first reachable one is returned. Falls back to the first
/// configured node if none are known to be reachable.
fn select_migration_target_node<'a>(
    remote: &'a Remote,
    target_endpoint: Option<&str>,
) -> Result<&'a NodeUrl, Error> {
    connection::ensure_remote_enabled(remote)?;
    match target_endpoint {
        Some(hostname) => remote
            .nodes
            .iter()
            .find(|n| n.hostname == hostname)
            .map(|ps| &**ps)
            .ok_or_else(|| format_err!("{hostname} not configured for target cluster")),
        None => {
            let cache = crate::remote_cache::RemoteMappingCache::get();
            remote
                .nodes
                .iter()
                .map(|ps| &**ps)
                .find(|n| cache.host_is_reachable(&remote.id, &n.hostname))
                .or_else(|| remote.nodes.first().map(|ps| &**ps))
                .ok_or_else(|| format_err!("no nodes configured for target cluster"))
        }
    }
}

/// Return where a migration to the given node of another remote goes.
///
/// The configured node only has an address, its name is known once the remote node mapping found
/// it.
fn remote_migration_target(remote: &Remote, node: &NodeUrl) -> MigrationTarget {
    let cache = crate::remote_cache::RemoteMappingCache::get();
    MigrationTarget {
        remote: remote.id.clone(),
        node: cache
            .info_by_hostname(&remote.id, &node.hostname)
            .and_then(|info| info.node_name())
            .map(str::to_string),
    }
}

/// Build the `target_endpoint` connection string for PVE's remote migration API.
fn build_migration_endpoint(remote: &Remote, node: &NodeUrl) -> Result<String, Error> {
    let authority: http::uri::Authority = node.hostname.parse()?;
    let mut endpoint = format!(
        "host={host},port={port},apitoken=PVEAPIToken={authid}={secret}",
        host = authority.host(),
        authid = remote.authid,
        secret = pdm_config::remotes::get_secret_token(remote)?,
        port = authority.port_u16().unwrap_or(8006),
    );
    if let Some(fp) = node.fingerprint.as_deref() {
        endpoint.reserve(fp.len() + ",fingerprint=".len());
        endpoint.push_str(",fingerprint=");
        endpoint.push_str(fp);
    }
    Ok(endpoint)
}

async fn guest_console_node(
    dispatch: &crate::api::remotes::shell::ConsoleDispatch,
    vmid: u32,
) -> Result<String, Error> {
    let pve = {
        let _guard = dispatch.guard()?;
        connect(&dispatch.remote)?
    };
    let result = find_node_for_vm(None, vmid, &*pve).await;
    drop(dispatch.guard()?);
    result
}

async fn guest_target(
    rpcenv: &mut dyn RpcEnvironment,
    remote: &str,
    node: Option<String>,
    vmid: u32,
    privilege: u64,
) -> Result<(Arc<PveClient>, String), Error> {
    let access = Access::new(rpcenv, &pdm_application())?;
    let guest = GuestRef { remote, node, vmid };
    let authorize = |access: &Access| guest.check(access, privilege);
    let (dispatch, node) = GuestDispatch::locate(&access, &guest, authorize).await?;
    Ok((dispatch.client, node))
}

async fn find_node_for_vm(
    node: Option<String>,
    vmid: u32,
    pve: &PveClient,
) -> Result<String, Error> {
    // FIXME: The pve client should cache the resources
    Ok(match node {
        Some(node) => node,
        None => pve
            .cluster_resources(Some(ClusterResourceKind::Vm))
            .await?
            .into_iter()
            .find(|entry| entry.vmid == Some(vmid))
            .and_then(|entry| entry.node)
            .ok_or_else(|| http_err!(NOT_FOUND, "no such vmid"))?,
    })
}

/// Run a per-node request on all nodes of a remote and combine the results.
///
/// Offline nodes are skipped and failing nodes are logged, so that a single unavailable node does
/// not fail the whole result. An error is returned only if every queried node failed.
async fn query_all_nodes<T, F, Fut>(
    remote: &str,
    pve: &Arc<PveClient>,
    request: F,
) -> Result<Vec<T>, Error>
where
    F: Fn(Arc<PveClient>, String) -> Fut,
    Fut: Future<Output = Result<Vec<T>, proxmox_client::Error>>,
{
    let requests = pve
        .list_nodes()
        .await?
        .into_iter()
        // A node without status data yet is reported as "unknown" even if it is reachable.
        .filter(|node| node.status != ClusterNodeIndexResponseStatus::Offline)
        .map(|node| {
            let response = request(Arc::clone(pve), node.node.clone());
            async move { (node.node, response.await) }
        });

    let responses: Vec<_> = futures::stream::iter(requests)
        .buffered(DEFAULT_MAX_CONNECTIONS_PER_REMOTE)
        .collect()
        .await;

    let mut list = Vec::new();
    let mut any_succeeded = false;
    let mut last_error = None;
    for (node, response) in responses {
        match response {
            Ok(items) => {
                list.extend(items);
                any_succeeded = true;
            }
            Err(err) => {
                log::warn!(
                    "failed to query node '{node}' of remote '{remote}' - {}",
                    crate::remote_error::describe(&err)
                );
                last_error = Some(err);
            }
        }
    }

    match last_error {
        Some(err) if !any_succeeded => Err(err.into()),
        _ => Ok(list),
    }
}

/// CPU (`VM.Config.CPU`), memory (`VM.Config.Memory`), and general options (`VM.Config.Options`)
/// of a QEMU guest that can be modified or reverted through PDM, plus tags (requiring
/// `Resource.Modify` on the remote).
pub(super) const QEMU_UPDATE_PROPERTIES: &[&str] = &[
    // VM.Config.CPU
    "sockets",
    "cores",
    "cpu",
    "vcpus",
    "cpulimit",
    "cpuunits",
    "numa",
    // VM.Config.Memory
    "memory",
    "balloon",
    "shares",
    "allow-ksm",
    // VM.Config.Options
    "name",
    "description",
    "tags",
    "onboot",
    // Changing, deleting, or reverting also requires System.Modify on `/resource/{remote}`.
    "startup",
    "ostype",
    "localtime",
    "startdate",
    "agent",
    "protection",
    "autostart",
    "keyboard",
    "migrate_downtime",
    "migrate_speed",
    "reboot",
    "tdf",
];

/// Properties of a QEMU guest that can be deleted through PDM.
pub(super) const QEMU_UPDATE_DELETABLE: &[&str] = &[
    "sockets",
    "cores",
    "cpu",
    "vcpus",
    "cpulimit",
    "cpuunits",
    "numa",
    "balloon",
    "shares",
    "allow-ksm",
    "name",
    "description",
    "tags",
    "onboot",
    "startup",
    "ostype",
    "localtime",
    "startdate",
    "agent",
    "protection",
    "autostart",
    "keyboard",
    "migrate_downtime",
    "migrate_speed",
    "reboot",
    "tdf",
];

/// CPU (`VM.Config.CPU`), memory (`VM.Config.Memory`), and general options (`VM.Config.Options`) of
/// an LXC guest that can be modified or reverted through PDM, plus hostname (`VM.Config.Network`,
/// matching VM name) and tags (requiring `Resource.Modify` on the remote).
pub(super) const LXC_UPDATE_PROPERTIES: &[&str] = &[
    // VM.Config.CPU
    "cores",
    "cpulimit",
    "cpuunits",
    // VM.Config.Memory
    "memory",
    "swap",
    // VM.Config.Network (hostname counterpart to QEMU name)
    "hostname",
    // VM.Config.Options
    "description",
    "tags",
    "onboot",
    "startup",
    "console",
    "tty",
    "cmode",
    "protection",
    "timezone",
    "debug",
];

/// Properties of an LXC guest that can be deleted through PDM.
pub(super) const LXC_UPDATE_DELETABLE: &[&str] = &[
    "cores",
    "cpulimit",
    "cpuunits",
    "swap",
    "hostname",
    "description",
    "tags",
    "onboot",
    "startup",
    "console",
    "tty",
    "cmode",
    "protection",
    "timezone",
    "debug",
];

const GUEST_UPDATE_META: &[&str] = &["delete", "revert", "digest"];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct GuestConfigUpdateChanges {
    pub(super) tags: bool,
    pub(super) startup: bool,
}

/// Validate a serialized guest configuration update against the allowed properties and deletable
/// settings, reject empty or invalid tags, and report whether the update modifies, deletes, or
/// reverts `tags` or `startup`.
pub(super) fn validate_guest_config_update(
    value: &serde_json::Value,
    properties: &[&str],
    deletable: &[&str],
) -> Result<GuestConfigUpdateChanges, Error> {
    let map = value
        .as_object()
        .ok_or_else(|| http_err!(BAD_REQUEST, "invalid guest config update object"))?;
    for key in map.keys() {
        let key = key.as_str();
        if !properties.contains(&key) && !GUEST_UPDATE_META.contains(&key) {
            http_bail!(BAD_REQUEST, "property '{key}' cannot be modified");
        }
    }

    let mut changes = GuestConfigUpdateChanges {
        startup: map.contains_key("startup"),
        ..Default::default()
    };

    if let Some(delete) = map.get("delete") {
        let Some(delete) = delete.as_array() else {
            http_bail!(BAD_REQUEST, "invalid 'delete' list");
        };
        for prop in delete {
            let Some(prop) = prop.as_str() else {
                http_bail!(BAD_REQUEST, "invalid property name in 'delete'");
            };
            if !deletable.contains(&prop) {
                http_bail!(BAD_REQUEST, "property '{prop}' cannot be deleted");
            }
            match prop {
                "tags" => changes.tags = true,
                "startup" => changes.startup = true,
                _ => {}
            }
        }
    }

    if let Some(revert) = map.get("revert") {
        let Some(revert) = revert.as_array() else {
            http_bail!(BAD_REQUEST, "invalid 'revert' list");
        };
        for prop in revert {
            let Some(prop) = prop.as_str() else {
                http_bail!(BAD_REQUEST, "invalid property name in 'revert'");
            };
            if !properties.contains(&prop) {
                http_bail!(BAD_REQUEST, "property '{prop}' cannot be reverted");
            }
            match prop {
                "tags" => changes.tags = true,
                "startup" => changes.startup = true,
                _ => {}
            }
        }
    }

    if let Some(tags) = map.get("tags") {
        let Some(tags) = tags.as_array() else {
            http_bail!(BAD_REQUEST, "invalid 'tags' list");
        };
        if tags.is_empty() {
            http_bail!(
                BAD_REQUEST,
                "tags cannot be empty; delete 'tags' to remove all tags"
            );
        }
        for tag in tags {
            let Some(tag) = tag.as_str() else {
                http_bail!(BAD_REQUEST, "invalid tag in 'tags'");
            };
            pdm_api_types::pve::PVE_TAG_SCHEMA
                .parse_simple_value(tag)
                .map_err(|err| http_err!(BAD_REQUEST, "invalid tag '{tag}': {err}"))?;
        }
        changes.tags = true;
    }

    Ok(changes)
}

fn check_remote_change_priv(
    changed: bool,
    remote: &str,
    remote_privs: u64,
    required_priv: u64,
    priv_name: &str,
    action: &str,
) -> Result<(), Error> {
    if changed && remote_privs & required_priv == 0 {
        http_bail!(
            FORBIDDEN,
            "{action} requires {priv_name} on /resource/{remote}"
        );
    }
    Ok(())
}

/// Returns true if the update changes tags and the caller lacks System.Modify on the remote. In
/// that case the caller must check the cluster's tag access rules.
fn check_tag_change_privs(
    changes_tags: bool,
    remote: &str,
    remote_privs: u64,
) -> Result<bool, Error> {
    check_remote_change_priv(
        changes_tags,
        remote,
        remote_privs,
        PRIV_RESOURCE_MODIFY,
        "Resource.Modify",
        "changing the tags of a guest",
    )?;
    Ok(changes_tags && remote_privs & PRIV_SYS_MODIFY == 0)
}

struct TagAccess {
    registered: HashSet<String>,
    case_sensitive: bool,
    mode: UserAllow,
    allowed: HashSet<String>,
}

impl TagAccess {
    async fn read(pve: &PveClient) -> Option<(Self, Vec<ClusterResource>)> {
        let options = pve.cluster_options().await.ok()?;
        // Without Sys.Audit, PVE omits both options even if they are set.
        if options.registered_tags.is_none() && options.user_tag_access.is_none() {
            let privs = pve.get_permissions(Some("/".into()), None).await.ok()?;
            privs.get("/")?.get("Sys.Audit")?;
        }
        let policy = Self::from_options(options);
        let guests = if policy.mode == UserAllow::Existing {
            pve.cluster_resources(Some(ClusterResourceKind::Vm))
                .await
                .ok()?
        } else {
            Vec::new()
        };
        Some((policy, guests))
    }

    fn from_options(options: ClusterOptions) -> Self {
        let case_sensitive = options
            .tag_style
            .and_then(|s| s.case_sensitive)
            .unwrap_or(false);
        let mut registered = options.registered_tags.unwrap_or_default();
        if !case_sensitive {
            for tag in &mut registered {
                tag.make_ascii_lowercase();
            }
        }
        let access = options.user_tag_access;
        Self {
            registered: registered.into_iter().collect(),
            case_sensitive,
            mode: access
                .as_ref()
                .and_then(|a| a.user_allow)
                .unwrap_or_default(),
            allowed: access
                .and_then(|a| a.user_allow_list)
                .unwrap_or_default()
                .into_iter()
                .collect(),
        }
    }

    fn add_guest_tags(&mut self, guests: Vec<ClusterResource>, can_audit: impl Fn(u32) -> bool) {
        for guest in guests {
            if !guest.vmid.is_some_and(&can_audit) {
                continue;
            }
            if let Some(tags) = guest.tags {
                self.allowed
                    .extend(pdm_api_types::pve::split_pve_tags(&tags));
            }
        }
    }

    fn needs_guest_config(&self) -> bool {
        self.mode != UserAllow::Free || !self.registered.is_empty()
    }

    fn restricted<'a>(&self, tags: &'a [String]) -> Vec<&'a str> {
        let mut selected: Vec<_> = tags
            .iter()
            .map(String::as_str)
            .filter(|tag| {
                let registered = if self.case_sensitive {
                    self.registered.contains(*tag)
                } else {
                    self.registered.contains(&tag.to_ascii_lowercase())
                };
                registered
                    || match self.mode {
                        UserAllow::Free => false,
                        // PVE checks the allow list before normalizing the requested tags.
                        UserAllow::List | UserAllow::Existing => !self.allowed.contains(*tag),
                        UserAllow::None | UserAllow::UnknownEnumValue(_) => true,
                    }
            })
            .collect();
        // PVE checks changed tag counts before it normalizes case and removes duplicates.
        selected.sort_unstable();
        selected
    }
}

fn check_tag_update(
    remote: &str,
    policy: Option<TagAccess>,
    change: TagChange<'_>,
    configs: impl FnOnce() -> Result<[(Option<String>, String); 2], Error>,
) -> Result<(), Error> {
    let TagChange {
        tags,
        revert,
        digest,
    } = change;
    let Some(policy) = policy else {
        http_bail!(
            FORBIDDEN,
            "changing guest tags requires System.Modify on /resource/{remote} when the cluster's tag access rules cannot be read"
        );
    };
    if !policy.needs_guest_config() {
        return Ok(());
    }

    let [(active, active_digest), (pending, pending_digest)] = configs()?;
    if active_digest != pending_digest || digest.as_ref().is_some_and(|d| d != &active_digest) {
        http_bail!(CONFLICT, "guest configuration changed while editing tags");
    }
    let active = pdm_api_types::pve::split_pve_tags(active.as_deref().unwrap_or_default());
    let pending = pdm_api_types::pve::split_pve_tags(pending.as_deref().unwrap_or_default());
    let requested = if revert.is_some_and(|props| props.iter().any(|p| p == "tags")) {
        &active[..]
    } else {
        tags.unwrap_or_default()
    };
    let requested = policy.restricted(requested);
    if requested != policy.restricted(&active) || requested != policy.restricted(&pending) {
        http_bail!(
            FORBIDDEN,
            "changing tags restricted by the cluster requires System.Modify on /resource/{remote}"
        );
    }
    // Do not let the update remove a tag added after the check, even without a caller's digest.
    *digest = Some(active_digest);
    Ok(())
}

/// The tag-related parts of a guest configuration update.
struct TagChange<'a> {
    tags: Option<&'a [String]>,
    revert: Option<&'a [String]>,
    /// Pinned to the checked configuration when the cluster's tag rules apply.
    digest: &'a mut Option<String>,
}

/// Authorize a guest configuration update, including the cluster's tag rules for a caller without
/// System.Modify on the remote.
async fn authorize_config_update(
    access: &Access,
    guest: &GuestRef<'_>,
    kind: GuestType,
    changes: GuestConfigUpdateChanges,
    tag_change: TagChange<'_>,
) -> Result<(Remote, Arc<PveClient>, String), Error> {
    let check = |access: &Access| {
        guest.check(access, PRIV_RESOURCE_MODIFY)?;
        let privs = access.privs(&["resource", guest.remote]);
        if kind == GuestType::Qemu {
            check_qemu_startup_change_privs(changes.startup, guest.remote, privs)?;
        }
        check_tag_change_privs(changes.tags, guest.remote, privs)
    };
    let (mut dispatch, node) = GuestDispatch::locate(access, guest, check).await?;
    if dispatch.checked {
        enforce_cluster_tag_rules(&mut dispatch, &node, guest.vmid, kind, tag_change).await?;
    }
    Ok((dispatch.remote, dispatch.client, node))
}

/// Apply the cluster's tag rules to a tag change, and pin the update to the guest configuration
/// they were checked against.
async fn enforce_cluster_tag_rules<A>(
    dispatch: &mut GuestDispatch<A, bool>,
    node: &str,
    vmid: u32,
    kind: GuestType,
    change: TagChange<'_>,
) -> Result<(), Error>
where
    A: Fn(&Access) -> Result<bool, Error>,
{
    let client = &dispatch.client;
    let rules = TagAccess::read(&**client).await;
    let read = async |current| -> Result<_, Error> {
        match kind {
            GuestType::Qemu => {
                let c = client
                    .qemu_get_config(node, vmid, Some(current), None)
                    .await?;
                Ok((c.tags, c.digest))
            }
            GuestType::Lxc => {
                let c = client
                    .lxc_get_config(node, vmid, Some(current), None)
                    .await?;
                Ok((c.tags, c.digest))
            }
        }
    };
    let configs = if rules
        .as_ref()
        .is_some_and(|(policy, _)| policy.needs_guest_config())
    {
        Some(async { Ok([read(true).await?, read(false).await?]) }.await)
    } else {
        None
    };
    dispatch.recheck(None)?;
    if !dispatch.checked {
        return Ok(());
    }
    let remote = &dispatch.remote.id;
    let policy = rules.map(|(mut policy, guests)| {
        policy.add_guest_tags(guests, |id| {
            let path = ["resource", remote, "guest", &id.to_string()];
            dispatch.access.may_audit(&path)
        });
        policy
    });
    check_tag_update(remote, policy, change, || {
        configs.expect("restricted policy needs guest configurations")
    })
}

/// Refuse an update of a QEMU VM that changes, deletes, or reverts its startup order unless the
/// caller has System.Modify on the remote itself, given the privileges on it.
///
/// Proxmox VE requires `Sys.Modify` on `/` for `startup` on VMs, whereas container startup order
/// only requires modifying the container's configuration.
pub(super) fn check_qemu_startup_change_privs(
    changes_startup: bool,
    remote: &str,
    remote_privs: u64,
) -> Result<(), Error> {
    check_remote_change_priv(
        changes_startup,
        remote,
        remote_privs,
        PRIV_SYS_MODIFY,
        "System.Modify",
        "changing, deleting, or reverting the startup order of a VM",
    )
}

struct MigrationDispatch {
    client: Arc<PveClient>,
    node: String,
    target_endpoint: String,
    target: MigrationTarget,
}

async fn prepare_migration(
    access: &Access,
    source: GuestRef<'_>,
    target: &str,
    target_vmid: Option<u32>,
    target_endpoint: Option<&str>,
    delete: bool,
) -> Result<MigrationDispatch, Error> {
    let migrate = pdm_api_types::PRIV_RESOURCE_MIGRATE;
    let destination = GuestRef {
        remote: target,
        node: None,
        vmid: target_vmid.unwrap_or(source.vmid),
    };
    let authorize = |access: &Access| {
        let delete = if delete { PRIV_RESOURCE_DELETE } else { 0 };
        source.check(access, migrate | delete)?;
        destination.check(access, migrate)
    };
    let mut dispatch = GuestDispatch::connect(access, source.remote, authorize)?;
    if source.remote == target {
        bail!("source and destination clusters must be different");
    }
    let result = find_node_for_vm(source.node.clone(), source.vmid, &*dispatch.client).await;

    // Pair the target endpoint with its shadow credential under the remote writer's lock.
    let lock = pdm_config::remotes::lock_config()?;
    dispatch.recheck(Some(&lock))?;
    let node = result?;
    let target = get_remote(dispatch.access.remotes()?, target)?;
    let endpoint = select_migration_target_node(target, target_endpoint)?;
    Ok(MigrationDispatch {
        client: dispatch.client,
        node,
        target_endpoint: build_migration_endpoint(target, endpoint)?,
        target: remote_migration_target(target, endpoint),
    })
}

#[api(
    input: {
        properties: {
            hostname: {
                type: String,
                format: &HOST_OPTIONAL_PORT_FORMAT,
                description: "Hostname (with optional port) of the target remote",
            },
            fingerprint: {
                schema: CERT_FINGERPRINT_SHA256_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        permission:
            &Permission::Privilege(&["resource"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Probe the hosts TLS certificate.
///
/// If the certificate is not trusted with the given parameters, returns the certificate
/// information.
async fn probe_tls(
    hostname: String,
    fingerprint: Option<String>,
) -> Result<TlsProbeOutcome, Error> {
    let endpoint = hostname.clone();
    let given = crate::remote_error::Fingerprint::Given(fingerprint.is_some());
    connection::run_remote_operation(&endpoint, given, async move {
        probe_tls_connection(RemoteType::Pve, hostname, fingerprint).await
    })
    .await
}

#[api(
    input: {
        properties: {
            hostname: {
                type: String,
                format: &HOST_OPTIONAL_PORT_FORMAT,
                description: "Hostname (with optional port) of the target remote",
            },
            fingerprint: {
                schema: CERT_FINGERPRINT_SHA256_SCHEMA,
                optional: true,
            },
            "authid": {
                type: Authid,
            },
            "token": {
                type: String,
                description: "The token secret or the user password.",
            },
        },
    },
    access: {
        permission:
            &Permission::Privilege(&["resource"], PRIV_RESOURCE_MODIFY, false),
    },
    returns: { type: Remote },
)]
/// Scans the given connection info for pve cluster information.
pub async fn scan_remote_pve(
    hostname: String,
    fingerprint: Option<String>,
    authid: Authid,
    token: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Remote, Error> {
    let access = Access::new(rpcenv, &app)?;
    let endpoint = hostname.clone();
    let given = crate::remote_error::Fingerprint::Given(fingerprint.is_some());
    connection::run_remote_operation(&endpoint, given, async move {
        let mut remote = Remote {
            ty: RemoteType::Pve,
            id: String::new(),
            nodes: vec![PropertyString::new(NodeUrl {
                hostname,
                fingerprint,
            })],
            authid: authid.clone(),
            token,
            web_url: None,
            folder: None,
            disable: None,
        };

        let client = connect_or_login(&remote).await.map_err(|err| {
            // a failed request keeps its type for the status of the answer, other errors keep
            // their causes in the text, which the answer would leave out
            if crate::remote_error::classify_error(&err).is_some() {
                err.context("could not login")
            } else {
                format_err!("could not login: {err:#}")
            }
        })?;

        let nodes: Vec<_> = client
            .list_nodes()
            .await?
            .into_iter()
            .map(scanned_node_url)
            .collect();

        if nodes.is_empty() {
            bail!("no node list returned");
        }

        remote.nodes = nodes;

        if let Ok(status) = client.cluster_status().await {
            // Two remotes of one cluster would list its guests twice.
            if let Some(cluster_id) = crate::remote_cache::cluster_id(&status) {
                if let Some(existing) = remote_of_cluster(access.remotes()?, &cluster_id) {
                    return Err(cluster_conflict(&existing, |path| access.privs(path)));
                }
            }
            if let Some(cluster) = status
                .into_iter()
                .find(|entry| entry.ty == ClusterNodeStatusType::Cluster)
            {
                remote.id = cluster.name;
            }
        }

        if remote.id.is_empty() {
            // we did not get a cluster name, so fall back to the first nodename
            remote.id = remote
                .nodes
                .first()
                .map(|node| node.hostname.clone())
                .unwrap_or_default();
        }

        Ok(remote)
    })
    .await
}

/// The configured remote that last reported `cluster_id`.
fn remote_of_cluster(config: &SectionConfigData<Remote>, cluster_id: &str) -> Option<String> {
    let mapping = crate::remote_cache::RemoteMappingCache::get();
    config
        .iter()
        .find(|(_, remote)| mapping.cluster_id(&remote.id) == Some(cluster_id))
        .map(|(_, remote)| remote.id.clone())
}

/// The error for a scanned cluster that `existing` already manages, which names that remote only
/// to a user who may see it: adding remotes needs no privilege on the existing ones.
fn cluster_conflict(existing: &str, lookup_privs: impl Fn(&[&str]) -> u64) -> Error {
    if lookup_privs(&["resource", existing]) & PRIV_RESOURCE_AUDIT != 0 {
        http_err!(CONFLICT, "remote '{existing}' already manages this cluster")
    } else {
        http_err!(
            CONFLICT,
            "another configured remote already manages this cluster"
        )
    }
}

fn scanned_node_url(node: pve_api_types::ClusterNodeIndexResponse) -> PropertyString<NodeUrl> {
    PropertyString::new(NodeUrl {
        hostname: node.node,
        fingerprint: node.ssl_fingerprint,
    })
}

#[api(
    input: {
        properties: {
            hostname: {
                type: String,
                format: &HOST_OPTIONAL_PORT_FORMAT,
                description: "Hostname (with optional port) of the target remote",
            },
            fingerprint: {
                schema: CERT_FINGERPRINT_SHA256_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        permission:
            &Permission::Privilege(&["resource"], PRIV_RESOURCE_MODIFY, false),
    },
    returns: {
        type: Array,
        description: "A list of realms of a PVE remote.",
        items: {
            type: ListRealm,
        }
    },
)]
/// List available authentication realms of a PVE remote.
pub async fn list_realm_remote_pve(
    hostname: String,
    fingerprint: Option<String>,
) -> Result<Vec<ListRealm>, Error> {
    let endpoint = hostname.clone();
    let given = crate::remote_error::Fingerprint::Given(fingerprint.is_some());
    connection::run_remote_operation(&endpoint, given, async move {
        // dummy remote to connect
        let remote = Remote {
            ty: RemoteType::Pve,
            id: String::new(),
            nodes: vec![PropertyString::new(NodeUrl {
                hostname,
                fingerprint,
            })],
            authid: "root@pam".parse()?,
            token: String::new(),
            web_url: None,
            folder: None,
            disable: None,
        };

        let client = connection::make_onboarding_pve_client(&remote)?;
        let list = client.list_domains().await?;

        Ok(list)
    })
    .await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Return the remote's cluster options.
pub async fn get_options(remote: String) -> Result<serde_json::Value, Error> {
    let options = connect_to_remote_by_id(&remote)?.cluster_options().await?;

    Ok(serde_json::to_value(options)?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
        },
    },
    returns: { type: RemoteUpdateSummary },
    access: {
        // correct permission?
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Return the cached update information about a remote.
pub async fn get_updates(remote: String) -> Result<RemoteUpdateSummary, Error> {
    let update_summary = get_available_updates_for_remote(&remote).await?;

    Ok(update_summary)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::scanned_node_url;

    #[test]
    fn tag_changes_need_the_remote() {
        use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY};

        use super::check_tag_change_privs;

        // a caller with privileges on a guest only has none on the remote itself
        assert!(!check_tag_change_privs(false, "remote", 0).unwrap());
        assert!(check_tag_change_privs(true, "remote", 0).is_err());
        assert!(check_tag_change_privs(true, "remote", PRIV_RESOURCE_AUDIT).is_err());
        assert!(check_tag_change_privs(true, "remote", PRIV_RESOURCE_MODIFY).unwrap());
        let both = PRIV_RESOURCE_MODIFY | pdm_api_types::PRIV_SYS_MODIFY;
        assert!(!check_tag_change_privs(true, "remote", both).unwrap());
    }

    #[test]
    fn restricted_tag_changes_need_sys_modify() {
        use super::{TagAccess, TagChange, check_tag_update};

        // A missing tag list deletes all tags unless the request reverts them.
        for (mode, active, pending, tags, revert, sensitive, allowed) in [
            ("free", "", "", Some("Prod"), false, false, false),
            ("free", "prod", "prod", None, false, false, false),
            (
                "free",
                "prod;dev",
                "prod;dev",
                Some("test;prod"),
                false,
                false,
                true,
            ),
            ("free", "", "", Some("Prod"), false, true, true),
            ("free", "prod", "", None, true, false, false),
            ("free", "dev", "test", None, true, false, true),
            ("list", "", "", Some("dev"), false, false, true),
            ("list", "", "", Some("Dev"), false, false, false),
            ("list", "", "", Some("prod"), false, false, false),
            ("list", "test", "test", None, false, false, false),
            ("existing", "dev", "dev", Some("test"), false, false, true),
            ("existing", "", "", Some("hidden"), false, false, false),
            ("none", "", "", Some("dev"), false, false, false),
            (
                "none",
                "dev;dev",
                "dev;dev",
                Some("dev"),
                false,
                false,
                false,
            ),
            (
                "none",
                "dev;prod",
                "prod;dev",
                Some("dev;prod"),
                false,
                false,
                true,
            ),
        ] {
            let mut policy = TagAccess::from_options(
                serde_json::from_value(json!({
                    "allowed-tags": ["hidden"],
                    "registered-tags": ["prod"],
                    "tag-style": { "case-sensitive": sensitive },
                    "user-tag-access": { "user-allow": mode, "user-allow-list": ["prod", "dev"] },
                }))
                .unwrap(),
            );
            if mode == "existing" {
                let guests = serde_json::from_value(json!([
                    {"type": "qemu", "id": "qemu/100", "vmid": 100, "tags": "test"},
                    {"type": "lxc", "id": "lxc/101", "vmid": 101, "tags": "hidden"},
                ]))
                .unwrap();
                policy.add_guest_tags(guests, |vmid| vmid == 100);
            }
            let tags = tags.map(pdm_api_types::pve::split_pve_tags);
            let revert = revert.then(|| vec!["tags".to_string()]);
            let mut digest = None;
            let change = TagChange {
                tags: tags.as_deref(),
                revert: revert.as_deref(),
                digest: &mut digest,
            };
            let result = check_tag_update("remote", Some(policy), change, || {
                Ok([active, pending].map(|tags| (Some(tags.to_string()), "digest".into())))
            });
            assert_eq!(
                result.is_ok(),
                allowed,
                "{mode}: {active:?}/{pending:?} -> {tags:?}"
            );
            assert_eq!(digest.as_deref(), allowed.then_some("digest"));
        }

        let change = TagChange {
            tags: None,
            revert: None,
            digest: &mut None,
        };
        let err = check_tag_update("remote", None, change, || unreachable!()).unwrap_err();
        assert!(
            err.to_string()
                .contains("System.Modify on /resource/remote")
        );
    }

    #[test]
    fn qemu_startup_changes_need_sys_modify_on_remote() {
        use http::StatusCode;
        use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY, PRIV_SYS_MODIFY};
        use proxmox_router::HttpError;
        use pve_api_types::UpdateQemuConfig;

        use super::{
            GuestConfigUpdateChanges, QEMU_UPDATE_DELETABLE, QEMU_UPDATE_PROPERTIES,
            check_qemu_startup_change_privs, validate_guest_config_update,
        };

        let modify = serde_json::to_value(UpdateQemuConfig {
            startup: Some("order=1".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            validate_guest_config_update(&modify, QEMU_UPDATE_PROPERTIES, QEMU_UPDATE_DELETABLE)
                .unwrap(),
            GuestConfigUpdateChanges {
                tags: false,
                startup: true,
            }
        );

        let delete = json!({ "delete": ["startup"] });
        assert!(
            validate_guest_config_update(&delete, QEMU_UPDATE_PROPERTIES, QEMU_UPDATE_DELETABLE)
                .unwrap()
                .startup
        );

        let revert = json!({ "revert": ["startup"] });
        assert!(
            validate_guest_config_update(&revert, QEMU_UPDATE_PROPERTIES, QEMU_UPDATE_DELETABLE)
                .unwrap()
                .startup
        );

        let unrelated = json!({ "name": "web" });
        assert!(
            !validate_guest_config_update(
                &unrelated,
                QEMU_UPDATE_PROPERTIES,
                QEMU_UPDATE_DELETABLE
            )
            .unwrap()
            .startup
        );

        assert!(check_qemu_startup_change_privs(false, "remote", 0).is_ok());
        for privs in [0, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY] {
            let err = check_qemu_startup_change_privs(true, "remote", privs)
                .unwrap_err()
                .downcast::<HttpError>()
                .unwrap();
            assert_eq!(err.code, StatusCode::FORBIDDEN);
            assert!(err.message.contains("System.Modify"), "{}", err.message);
            assert!(err.message.contains("/resource/remote"), "{}", err.message);
        }
        assert!(check_qemu_startup_change_privs(true, "remote", PRIV_SYS_MODIFY).is_ok());
    }

    #[test]
    fn guest_config_update_validation() {
        use pve_api_types::{UpdateLxcConfig, UpdateQemuConfig};

        use super::{
            LXC_UPDATE_DELETABLE, LXC_UPDATE_PROPERTIES, QEMU_UPDATE_DELETABLE,
            QEMU_UPDATE_PROPERTIES, validate_guest_config_update,
        };

        let qemu = UpdateQemuConfig {
            name: Some("web".into()),
            sockets: Some(2),
            cores: Some(4),
            memory: Some("2048".into()),
            balloon: Some(1024),
            agent: Some("enabled=1".into()),
            tags: Some(vec!["prod".into()]),
            revert: Some(vec!["memory".into(), "cores".into()]),
            ..Default::default()
        };
        let value = serde_json::to_value(&qemu).unwrap();
        let changes =
            validate_guest_config_update(&value, QEMU_UPDATE_PROPERTIES, QEMU_UPDATE_DELETABLE)
                .unwrap();
        assert!(changes.tags);
        assert!(!changes.startup);

        let lxc = UpdateLxcConfig {
            hostname: Some("ct".into()),
            cores: Some(2),
            memory: Some(512),
            swap: Some(0),
            tty: Some(4),
            delete: Some(vec!["cores".into(), "tags".into()]),
            revert: Some(vec!["swap".into()]),
            ..Default::default()
        };
        let value = serde_json::to_value(&lxc).unwrap();
        let changes =
            validate_guest_config_update(&value, LXC_UPDATE_PROPERTIES, LXC_UPDATE_DELETABLE)
                .unwrap();
        assert!(changes.tags);
        assert!(!changes.startup);

        let revert_tags = json!({ "revert": ["tags"] });
        assert!(
            validate_guest_config_update(
                &revert_tags,
                QEMU_UPDATE_PROPERTIES,
                QEMU_UPDATE_DELETABLE
            )
            .unwrap()
            .tags
        );

        let no_tags = serde_json::to_value(UpdateQemuConfig {
            description: Some("notes".into()),
            ..Default::default()
        })
        .unwrap();
        let changes =
            validate_guest_config_update(&no_tags, QEMU_UPDATE_PROPERTIES, QEMU_UPDATE_DELETABLE)
                .unwrap();
        assert!(!changes.tags);
        assert!(!changes.startup);

        // Reject root-only, HWType, disk, and network properties on modify, delete, and revert.
        for key in [
            "affinity",
            "args",
            "hookscript",
            "amd-sev",
            "intel-tdx",
            "spice_enhancements",
            "bios",
            "boot",
            "lock",
            "template",
            "net0",
            "scsi0",
        ] {
            let bad_prop = json!({ key: "x" });
            assert!(
                validate_guest_config_update(
                    &bad_prop,
                    QEMU_UPDATE_PROPERTIES,
                    QEMU_UPDATE_DELETABLE
                )
                .is_err(),
                "{key}"
            );
            let bad_revert = json!({ "revert": [key] });
            assert!(
                validate_guest_config_update(
                    &bad_revert,
                    QEMU_UPDATE_PROPERTIES,
                    QEMU_UPDATE_DELETABLE
                )
                .is_err(),
                "revert {key}"
            );
        }
        for key in [
            "features",
            "hookscript",
            "lock",
            "template",
            "unprivileged",
            "rootfs",
            "net0",
        ] {
            let bad_prop = json!({ key: "x" });
            assert!(
                validate_guest_config_update(
                    &bad_prop,
                    LXC_UPDATE_PROPERTIES,
                    LXC_UPDATE_DELETABLE
                )
                .is_err(),
                "lxc {key}"
            );
        }
        let bad_delete = json!({ "delete": ["memory"] });
        assert!(
            validate_guest_config_update(
                &bad_delete,
                QEMU_UPDATE_PROPERTIES,
                QEMU_UPDATE_DELETABLE
            )
            .is_err()
        );
        assert!(
            validate_guest_config_update(&bad_delete, LXC_UPDATE_PROPERTIES, LXC_UPDATE_DELETABLE)
                .is_err()
        );
        let empty_tags = json!({ "tags": [] });
        assert!(
            validate_guest_config_update(
                &empty_tags,
                QEMU_UPDATE_PROPERTIES,
                QEMU_UPDATE_DELETABLE
            )
            .is_err()
        );
    }

    #[test]
    fn guest_config_update_parameters_accept_minimal_updates() {
        use proxmox_schema::ObjectSchemaType;

        use super::{lxc, qemu};

        for params in [
            json!({ "remote": "pve", "vmid": 100, "memory": "2048" }),
            json!({ "remote": "pve", "vmid": 100, "delete": ["name"] }),
        ] {
            qemu::API_METHOD_QEMU_UPDATE_CONFIG
                .parameters
                .verify_json(&params)
                .unwrap_or_else(|err| panic!("qemu update rejected {params}: {err}"));
        }

        for params in [
            json!({ "remote": "pve", "vmid": 100, "memory": 2048 }),
            json!({ "remote": "pve", "vmid": 100, "delete": ["hostname"] }),
        ] {
            lxc::API_METHOD_LXC_UPDATE_CONFIG
                .parameters
                .verify_json(&params)
                .unwrap_or_else(|err| panic!("lxc update rejected {params}: {err}"));
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn cluster_conflict_names_only_remotes_the_user_may_see() {
        use proxmox_access_control::acl::AclTree;

        use pdm_api_types::{Authid, PRIV_RESOURCE_MODIFY};

        use super::cluster_conflict;

        static ACCESS_CONTROL_CONFIG: pdm_api_types::AccessControlConfig =
            pdm_api_types::AccessControlConfig;
        // another test may have set it up already
        let _ = proxmox_access_control::init::init_access_config(&ACCESS_CONTROL_CONFIG);

        let user: Authid = "user@pdm".parse().unwrap();
        let message = |acl: &AclTree| {
            cluster_conflict("pve-a", |path| acl.lookup_privs(&user, path)).to_string()
        };

        // enough to add remotes, but not inherited by the existing ones
        let mut acl = AclTree::new();
        acl.insert_user_role("/resource", &user, "Administrator", false);
        assert_ne!(
            acl.lookup_privs(&user, &["resource"]) & PRIV_RESOURCE_MODIFY,
            0
        );
        assert_eq!(
            message(&acl),
            "another configured remote already manages this cluster"
        );

        acl.insert_user_role("/resource/pve-a", &user, "Auditor", true);
        assert_eq!(message(&acl), "remote 'pve-a' already manages this cluster");
    }

    #[test]
    fn scanned_node_keeps_api_fingerprint() {
        let node = serde_json::from_value(json!({
            "node": "node-a",
            "ssl_fingerprint": "AA:BB:CC",
            "status": "online",
        }))
        .unwrap();

        let node = scanned_node_url(node).into_inner();

        assert_eq!(node.hostname, "node-a");
        assert_eq!(node.fingerprint.as_deref(), Some("AA:BB:CC"));
    }

    /// The guests and tasks of a cluster are listed per node: if every node fails, the client
    /// error stays typed so the REST server mapper can answer with a gateway status.
    #[tokio::test]
    async fn all_nodes_failing_keep_typed_client_error() {
        use std::sync::Arc;

        use http::StatusCode;
        use pve_api_types::ClusterNodeIndexResponse;

        use super::{PveClient, query_all_nodes};
        use crate::remote_error::{FailureKind, classify_error};

        struct Cluster;

        #[async_trait::async_trait]
        impl pve_api_types::client::PveClient for Cluster {
            async fn list_nodes(
                &self,
            ) -> Result<Vec<ClusterNodeIndexResponse>, proxmox_client::Error> {
                let nodes = json!([
                    { "node": "n1", "status": "online" },
                    { "node": "n2", "status": "online" },
                ]);
                Ok(serde_json::from_value(nodes).unwrap())
            }
        }

        let pve: Arc<PveClient> = Arc::new(Cluster);
        let err = query_all_nodes("remote", &pve, |_, _| async {
            Err::<Vec<()>, _>(proxmox_client::Error::Api(
                StatusCode::FORBIDDEN,
                "Permission check failed (/nodes/n2, Sys.Audit)".into(),
            ))
        })
        .await
        .unwrap_err();
        assert_eq!(classify_error(&err), Some(FailureKind::Forbidden));
    }

    #[test]
    fn get_remote_for_node_refuses_aliases() {
        use http::StatusCode;
        use pdm_api_types::remotes::Remote;
        use proxmox_router::HttpError;
        use proxmox_section_config::typed::ApiSectionDataEntry;

        use super::get_remote_for_node;

        let config = Remote::parse_section_config(
            "test",
            "\
pve: pve-prod
\tauthid admin@test!token
\tnodes 10.0.0.1
\ttoken secret

pbs: pbs-backup
\tauthid backup@test!token
\tnodes 10.0.0.2
\ttoken secret
",
        )
        .unwrap();

        let pve = get_remote_for_node(&config, "pve-prod", "pve1").unwrap();
        assert_eq!(pve.id, "pve-prod");

        let err = get_remote_for_node(&config, "pve-prod", "localhost")
            .unwrap_err()
            .downcast::<HttpError>()
            .unwrap();
        assert_eq!(err.code, StatusCode::NOT_FOUND);
        assert_eq!(err.message, "no such node 'localhost'");

        for node in ["localhost", "pbs1"] {
            let err = get_remote_for_node(&config, "pbs-backup", node).unwrap_err();
            assert!(err.to_string().contains("not a pve remote"), "{err}");
        }

        let err = get_remote_for_node(&config, "no-such-remote", "pve1")
            .unwrap_err()
            .downcast::<HttpError>()
            .unwrap();
        assert_eq!(err.code, StatusCode::NOT_FOUND);
    }
}
