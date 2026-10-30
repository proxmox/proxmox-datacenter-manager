//! Manage PVE instances.

use std::future::Future;
use std::sync::Arc;

use anyhow::{Context, Error, bail, format_err};
use futures::StreamExt;

use proxmox_access_control::CachedUserInfo;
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
use pdm_api_types::resource::PveResource;
use pdm_api_types::{
    Authid, CERT_FINGERPRINT_SHA256_SCHEMA, HOST_OPTIONAL_PORT_FORMAT, PRIV_RESOURCE_AUDIT,
    PRIV_RESOURCE_DELETE, PRIV_RESOURCE_MODIFY, RemoteUpid,
};

use pve_api_types::ClusterNodeIndexResponseStatus;
use pve_api_types::ClusterNodeStatus;
use pve_api_types::ListRealm;
use pve_api_types::PveUpid;
use pve_api_types::{ClusterResourceKind, ClusterResourceType};

use super::resources::{map_pve_lxc, map_pve_node, map_pve_qemu, map_pve_storage};

use crate::api::remotes::RemoteIterator;
use crate::connection::PveClient;
use crate::connection::{self, probe_tls_connection};
use crate::parallel_fetcher::DEFAULT_MAX_CONNECTIONS_PER_REMOTE;
use crate::remote_tasks;
use crate::remote_updates::get_available_updates_for_remote;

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
    let remote_upid = remote_tasks::track_running_pve_task(remote, upid).await?;
    Ok(remote_upid)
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
fn list_remotes(rpcenv: &mut dyn RpcEnvironment) -> Result<Vec<RemoteListEntry>, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    Ok(RemoteIterator::new(pdm_config::remotes::instance())?
        .remote_type(RemoteType::Pve)
        .any_privs(&user_info, &auth_id, PRIV_RESOURCE_AUDIT)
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
) -> Result<Vec<pve_api_types::ClusterNodeIndexResponse>, Error> {
    Ok(connect_to_remote_by_id(&remote)?.list_nodes().await?)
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
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Query the cluster's resources.
///
// FIXME: Use more fine grained permissions and filter on:
//   - `/resource/{remote-id}/{resource-type=guest,storage}/{resource-id}`
pub async fn cluster_resources(
    remote: String,
    kind: Option<ClusterResourceKind>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<PveResource>, Error> {
    let user_info = CachedUserInfo::new()?;
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    if !user_info.any_privs_below(&auth_id, &["resource", &remote], PRIV_RESOURCE_AUDIT)? {
        http_bail!(FORBIDDEN, "user has no access to resource list");
    }

    let cluster_resources = connect_to_remote_by_id(&remote)?
        .cluster_resources(kind)
        .await?
        .into_iter()
        .filter_map(|r| map_pve_resource(&remote, r));

    Ok(cluster_resources.collect())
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
// FIXME: Use more fine grained permissions and filter on:
//   - `/resource/{remote-id}/{resource-type=node}/{resource-id}`
pub async fn cluster_status(
    remote: String,
    target_endpoint: Option<String>,
) -> Result<Vec<ClusterNodeStatus>, Error> {
    let (remotes, _) = pdm_config::remotes::config()?;
    let remote = get_remote(&remotes, &remote)?;
    // without a target endpoint, any endpoint of the remote can answer, so a lost node does not
    // keep the status from being read
    let client = match target_endpoint.as_deref() {
        Some(endpoint) => connection::make_pve_client_with_endpoint(remote, Some(endpoint))?,
        None => connection::make_pve_client(remote)?,
    };
    let status = client.cluster_status().await?;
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

/// Common permission checks between listing qemu & lxc guests.
///
/// Returns the data commonly reused afterwards: (auth_id, CachedUserInfo, top_level_allowed).
fn check_guest_list_permissions(
    remote: &str,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(Authid, Arc<CachedUserInfo>, bool), Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    let user_info = CachedUserInfo::new()?;

    if !user_info.any_privs_below(&auth_id, &["resource", remote], PRIV_RESOURCE_AUDIT)? {
        http_bail!(FORBIDDEN, "user has no access to resource list");
    }

    let top_level_allowed =
        0 != PRIV_RESOURCE_AUDIT & user_info.lookup_privs(&auth_id, &["resource", remote]);

    Ok((auth_id, user_info, top_level_allowed))
}

/// Shared permission check for a specific guest.
fn check_guest_permissions(
    auth_id: &Authid,
    user_info: &CachedUserInfo,
    remote: &str,
    privilege: u64,
    vmid: u32,
) -> bool {
    let auth_privs =
        user_info.lookup_privs(auth_id, &["resource", remote, "guest", &vmid.to_string()]);
    auth_privs & privilege != 0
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

fn check_guest_delete_perms(
    rpcenv: &mut dyn RpcEnvironment,
    remote: &str,
    vmid: u32,
) -> Result<(), Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    CachedUserInfo::new()?.check_privs(
        &auth_id,
        &["resource", remote, "guest", &vmid.to_string()],
        PRIV_RESOURCE_DELETE,
        false,
    )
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
) -> Result<Remote, Error> {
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

        if let Ok(info) = client.cluster_config_join(None).await {
            if let Some(Some(name)) = info.totem.get("cluster_name").map(|name| name.as_str()) {
                remote.id = name.to_string();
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
