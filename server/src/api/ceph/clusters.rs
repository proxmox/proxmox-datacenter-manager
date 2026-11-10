//! `/ceph/clusters` - list registered Ceph clusters, read their state and run maintenance actions.
//!
//! Cluster reads and actions are forwarded through a PVE member of the cluster (see
//! [`crate::ceph::dispatch`]); access is enforced per cluster via the registry, derived from the
//! underlying remotes: reads need `Resource.Audit` on the remote of any member, the actions, which
//! affect the whole cluster, `System.Modify` on the remotes of all PVE members.

use anyhow::{Context, Error};
use serde_json::Value;

use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, list_subdirs_api_method,
};
use proxmox_schema::api;
use proxmox_section_config::typed::SectionConfigData;
use proxmox_sortable_macro::sortable;

use pdm_api_types::ceph::{
    CEPH_CLUSTER_ID_SCHEMA, CEPH_OSD_ID_SCHEMA, CephClusterListEntry, CephClusterMember,
    CephClusterStatus, CephMember, CephMemberKind,
};
use pdm_api_types::remotes::Remote;
use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_SYS_MODIFY, RemoteUpid, VIEW_ID_SCHEMA};

use pve_api_types::{CephFlagInfo, CephFs, CephMds, CephMgr, CephMon, CephPool, SetCephFlags};

use crate::acl::Access;
use crate::ceph::dispatch::{self, CephMemberClient};
use crate::ceph::{cache, registry};
use crate::context::PdmApplication;
use crate::views::{self, View};

/// Default freshness window for the cluster status read when the caller does not pass `max-age`.
const DEFAULT_STATUS_MAX_AGE: u64 = 30;
/// Freshness window for the status the cluster list overlays (health, quorum). The list never
/// fetches live; it shows last-known health refreshed by the periodic detection sweep. Kept above
/// twice the sweep interval (300s) so a single missed sweep does not blank a cluster's health to
/// "unknown".
const LIST_STATUS_MAX_AGE: i64 = 660;

fn member_remote_disabled(member: &CephMember, remotes: &SectionConfigData<Remote>) -> bool {
    member
        .remote
        .as_deref()
        .and_then(|id| remotes.get(id))
        .is_some_and(Remote::is_disabled)
}

/// Enforce audit access on the cluster and return its enabled members. Every cluster read goes
/// through here, so the access check cannot be skipped.
fn access_checked_members(access: &Access, cluster: &str) -> Result<Vec<CephMember>, Error> {
    let (mut config, _) = pdm_config::ceph::config()?;
    let remotes = access.remotes()?;
    let all_disabled = {
        let mut members = config.members_of(cluster).peekable();
        members.peek().is_some() && members.all(|m| member_remote_disabled(m, remotes))
    };
    if all_disabled {
        registry::check_cluster_access(access, &config, cluster, PRIV_RESOURCE_AUDIT)?;
        http_bail!(
            FORBIDDEN,
            "all member remotes of ceph cluster {cluster:?} are disabled"
        );
    }

    config
        .members
        .retain(|_, member| !member_remote_disabled(member, remotes));
    let (_cluster, members) =
        registry::lookup_cluster(access, &config, cluster, PRIV_RESOURCE_AUDIT)?;
    Ok(members)
}

/// Access-check the cluster and connect through one of its PVE members.
async fn connect(access: &Access, cluster: &str) -> Result<CephMemberClient, Error> {
    dispatch::connect_cluster(&access_checked_members(access, cluster)?).await
}

/// Check that the caller may change the whole cluster and connect through one of its PVE members
/// that still serves it, with its node online if the change goes to that node.
async fn connect_for_change(
    access: &Access,
    cluster: &str,
    node_bound: bool,
) -> Result<CephMemberClient, Error> {
    let (cluster, members) = {
        let (config, _) = pdm_config::ceph::config()?;
        registry::lookup_cluster_for_change(access, &config, cluster, PRIV_SYS_MODIFY)?
    };
    dispatch::connect_for_change(&cluster, &members, node_bound).await
}

#[api(
    input: {
        properties: {
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
        },
    },
    returns: {
        type: Array,
        description: "Registered Ceph clusters the caller can access.",
        items: { type: CephClusterListEntry },
    },
    access: {
        description: "Returns only clusters with at least one auditable PVE member. Limiting the \
            list to the clusters with a member on a node of a view needs Resource.Audit on \
            /view/{view}.",
        permission: &Permission::Anybody,
    },
)]
/// List registered Ceph clusters, filtered to those the caller can audit.
pub async fn list_clusters(
    view: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<CephClusterListEntry>, Error> {
    let access = Access::new(rpcenv, &app)?;
    if let Some(view) = &view {
        access.check_audit(&["view", view])?;
    }
    let view = views::get_optional_view(view.as_deref(), access.placement()?)?;

    let (mut config, _) = pdm_config::ceph::config()?;
    let remotes = access.remotes()?;
    config
        .members
        .retain(|_, member| !member_remote_disabled(member, remotes));
    let accessible = registry::accessible_clusters(&access, &config, PRIV_RESOURCE_AUDIT);

    let mut out = Vec::with_capacity(accessible.len());
    for (cluster, members) in accessible {
        // Unlike for resources, a view grants no access here: access derives from the remotes,
        // and the state of a cluster also covers its members outside of the view.
        if view
            .as_ref()
            .is_some_and(|view| !has_member_in_view(view, &members))
        {
            continue;
        }

        // Overlay the cached status (populated by detection and status reads); never fetch live
        // here. Absent/stale cache -> unknown. The summary gives the at-a-glance triage signals
        // (health, capacity, problem count) without a per-cluster fetch.
        let summary = cache::cached_status(&cluster.id, LIST_STATUS_MAX_AGE)
            .await
            .ok()
            .flatten()
            .map(|raw| cache::summarize_status(&cluster.id, &raw));
        let health = summary.as_ref().map(|s| s.health.clone());
        let bytes_used = summary.as_ref().map(|s| s.bytes_used);
        let bytes_total = summary.as_ref().map(|s| s.bytes_total);
        let bytes_avail = summary.as_ref().map(|s| s.bytes_avail);
        let osds_up = summary.as_ref().map(|s| s.osds_up);
        let osds_in = summary.as_ref().map(|s| s.osds_in);
        let osds_total = summary.as_ref().map(|s| s.osds_total);
        let mons_in_quorum = summary.as_ref().map(|s| s.mons_in_quorum);
        let mons_total = summary.as_ref().map(|s| s.mons_total);
        // Activity signals for at-a-glance triage: recovery/backfill running, reduced redundancy,
        // or storage pressure (any *FULL* check that is not muted, as for Ceph's overall health).
        let recovering = summary
            .as_ref()
            .map(|s| s.recovery_bytes_sec.is_some() || s.misplaced_ratio.is_some_and(|r| r > 0.0));
        let degraded = summary
            .as_ref()
            .map(|s| s.degraded_ratio.is_some_and(|r| r > 0.0));
        let nearfull = summary
            .as_ref()
            .map(|s| s.checks.iter().any(|c| !c.muted && c.code.contains("FULL")));
        let muted_count = summary
            .as_ref()
            .map(|s| s.checks.iter().filter(|c| c.muted).count() as i64);
        let problem_count = summary
            .as_ref()
            .map(|s| s.checks.iter().filter(|c| !c.muted).count() as i64);

        let display_name = cluster
            .display_name
            .clone()
            .unwrap_or_else(|| format!("ceph-{}", cluster.id.get(..8).unwrap_or(&cluster.id)));
        let remote = members.iter().find_map(|m| m.remote.clone());
        // A node on that representative remote, to deep-link into its Ceph panel.
        let node = remote.as_deref().and_then(|r| {
            members
                .iter()
                .find(|m| m.remote.as_deref() == Some(r))
                .and_then(|m| m.node.clone())
        });
        let mut remotes: Vec<String> = members
            .iter()
            .filter(|m| m.kind == CephMemberKind::Pve)
            .filter_map(|m| m.remote.clone())
            .collect();
        remotes.sort();
        remotes.dedup();
        out.push(CephClusterListEntry {
            cluster: cluster.id,
            display_name,
            state: cluster.state.unwrap_or_default(),
            member_count: members.len() as i64,
            health,
            remote,
            node,
            remotes,
            bytes_used,
            bytes_total,
            bytes_avail,
            osds_up,
            osds_in,
            osds_total,
            mons_in_quorum,
            mons_total,
            recovering,
            degraded,
            nearfull,
            problem_count,
            muted_count,
        });
    }
    Ok(out)
}

/// Whether a PVE member of the cluster is on a node of the view.
fn has_member_in_view(view: &View, members: &[CephMember]) -> bool {
    members
        .iter()
        .any(|member| match (member.kind, &member.remote, &member.node) {
            (CephMemberKind::Pve, Some(remote), Some(node)) => view.is_node_included(remote, node),
            _ => false,
        })
}

/// The raw `ceph status` for a cluster, served from the cache within `max_age` seconds or fetched
/// through a member and cached.
async fn cached_or_fetch_status(
    cluster: &str,
    members: &[CephMember],
    max_age: i64,
) -> Result<Value, Error> {
    if let Some(cached) = cache::cached_status(cluster, max_age).await? {
        return Ok(cached);
    }
    let status = dispatch::cluster_client(members)?
        .cluster_ceph_status()
        .await
        .map_err(|err| {
            crate::remote_error::http_error(
                format_args!("ceph cluster {cluster}: failed to read status"),
                &Error::from(err),
            )
        })?;
    cache::store_status(cluster, &status).await?;
    Ok(status)
}

#[api(
    input: {
        properties: {
            cluster: { schema: CEPH_CLUSTER_ID_SCHEMA },
            "max-age": {
                type: Integer,
                optional: true,
                minimum: 0,
                description: "Serve a cached status if it is younger than this many seconds.",
            },
        },
    },
    returns: { type: Object, description: "Raw `ceph status` output.", properties: {} },
    access: {
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on at least one Proxmox VE member remote of the \
            cluster.",
    },
)]
/// Cluster-wide Ceph status (the raw `ceph status` object), served from the cache within `max-age`
/// seconds or fetched fresh and cached.
pub async fn get_status(
    cluster: String,
    max_age: Option<u64>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Value, Error> {
    let members = access_checked_members(&Access::new(rpcenv, &app)?, &cluster)?;
    let max_age = max_age.unwrap_or(DEFAULT_STATUS_MAX_AGE) as i64;
    cached_or_fetch_status(&cluster, &members, max_age).await
}

#[api(
    input: {
        properties: {
            cluster: { schema: CEPH_CLUSTER_ID_SCHEMA },
            "max-age": {
                type: Integer,
                optional: true,
                minimum: 0,
                description: "Serve a cached status if it is younger than this many seconds.",
            },
        },
    },
    returns: { type: CephClusterStatus },
    access: {
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on at least one Proxmox VE member remote of the \
            cluster.",
    },
)]
/// Typed, summarized Ceph cluster status (health, capacity, OSD/MON/MGR/PG counts) for the
/// dashboard. Most fields come from the cached `ceph status` (so the UI binds typed fields instead
/// of parsing a raw blob); the fullest-pool and version fields are enriched from a live,
/// best-effort member read (see [`enrich_summary`]).
pub async fn get_summary(
    cluster: String,
    max_age: Option<u64>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<CephClusterStatus, Error> {
    let members = access_checked_members(&Access::new(rpcenv, &app)?, &cluster)?;
    let max_age = max_age.unwrap_or(DEFAULT_STATUS_MAX_AGE) as i64;
    let raw = cached_or_fetch_status(&cluster, &members, max_age).await?;
    let mut summary = cache::summarize_status(&cluster, &raw);
    enrich_summary(&cluster, &members, &mut summary).await;
    // Surface the registered membership on the overview; the members are already loaded above for
    // the access check, so this is free.
    summary.members = members
        .iter()
        .map(|m| CephClusterMember {
            kind: m.kind,
            remote: m.remote.clone(),
            node: m.node.clone(),
            site: m.site.clone(),
        })
        .collect();
    Ok(summary)
}

/// Add the fullest-pool and Ceph-version signals to a dashboard summary.
///
/// Both need a live member call (the cached `ceph status` carries neither), so this is best-effort:
/// a failure must not blank the dashboard, it just leaves the extra fields unset. The cluster list
/// never calls this, so the cheap overview stays fetch-free.
async fn enrich_summary(cluster: &str, members: &[CephMember], summary: &mut CephClusterStatus) {
    let conn = match dispatch::connect_cluster(members).await {
        Ok(conn) => conn,
        Err(_) => return,
    };
    let Some(node) = conn.member.node.as_deref() else {
        return;
    };

    match conn.client.list_ceph_pools(node).await {
        Ok(pools) => {
            if let Some((name, used)) = pools
                .iter()
                .filter_map(|p| {
                    p.percent_used
                        .filter(|u| u.is_finite())
                        .map(|u| (p.pool_name.clone(), u * 100.0))
                })
                .max_by(|a, b| a.1.total_cmp(&b.1))
            {
                summary.fullest_pool = Some(name);
                summary.fullest_pool_used = Some(used);
            }
        }
        Err(err) => log::warn!(
            "ceph cluster {cluster}: fullest-pool lookup failed: {}",
            crate::remote_error::describe(&err)
        ),
    }

    match conn.client.list_ceph_mon(node).await {
        Ok(mons) => {
            let versions: std::collections::BTreeSet<String> = mons
                .iter()
                .filter_map(|m| m.ceph_version_short.clone())
                .collect();
            summary.version_mixed = versions.len() > 1;
            summary.version = versions.into_iter().next_back();
        }
        Err(err) => log::warn!(
            "ceph cluster {cluster}: version lookup failed: {}",
            crate::remote_error::describe(&err)
        ),
    }
}

#[api(
    input: { properties: { cluster: { schema: CEPH_CLUSTER_ID_SCHEMA } } },
    returns: {
        type: Array,
        description: "Ceph OSD flags and their state.",
        items: { type: CephFlagInfo },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on at least one Proxmox VE member remote of the \
            cluster.",
    },
)]
/// Cluster-wide Ceph flags.
pub async fn list_flags(
    cluster: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<CephFlagInfo>, Error> {
    dispatch::cluster_client(&access_checked_members(
        &Access::new(rpcenv, &app)?,
        &cluster,
    )?)?
    .cluster_ceph_flags()
    .await
    .map_err(|err| {
        crate::remote_error::http_error(
            format_args!("ceph cluster {cluster}: failed to read flags"),
            &Error::from(err),
        )
    })
}

#[api(
    input: {
        properties: {
            cluster: { schema: CEPH_CLUSTER_ID_SCHEMA },
            flags: {
                type: SetCephFlags,
                flatten: true,
            },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        description: "Requires System.Modify on the remotes of all Proxmox VE members of the \
            cluster.",
        permission: &Permission::Anybody,
    },
)]
/// Set or clear global OSD flags of the cluster. Flags that are not passed keep their state. The
/// change runs as a task on the remote that the cluster is reached through.
pub async fn set_flags(
    cluster: String,
    flags: SetCephFlags,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<RemoteUpid, Error> {
    // Proxmox VE would run a task that changes nothing
    let changes = serde_json::to_value(&flags)?;
    if changes.as_object().is_none_or(|changes| changes.is_empty()) {
        http_bail!(BAD_REQUEST, "no flag to set or clear");
    }
    let access = Access::new(rpcenv, &app)?;
    let conn = connect_for_change(&access, &cluster, false).await?;
    let remote = conn
        .member
        .remote
        .clone()
        .context("pve ceph member has no remote")?;
    let upid = conn.client.set_ceph_flags(flags).await.map_err(|err| {
        crate::remote_error::http_error(
            format_args!("ceph cluster {cluster}: failed to change flags"),
            &Error::from(err),
        )
    })?;
    crate::api::pve::new_remote_upid(remote, upid).await
}

/// Mark an OSD in or out through a member of the cluster. Ceph runs these on the monitors, so any
/// member node that is online works, also when the node of the OSD is down.
async fn set_osd_in(
    access: &Access,
    cluster: &str,
    osdid: i64,
    mark_in: bool,
) -> Result<(), Error> {
    let conn = connect_for_change(access, cluster, true).await?;
    let node = conn
        .member
        .node
        .as_deref()
        .context("pve ceph member has no node")?;
    let (result, state) = if mark_in {
        (conn.client.ceph_osd_in(node, osdid).await, "in")
    } else {
        (conn.client.ceph_osd_out(node, osdid).await, "out")
    };
    result.map_err(|err| {
        crate::remote_error::http_error(
            format_args!("ceph cluster {cluster}: failed to mark osd.{osdid} {state}"),
            &Error::from(err),
        )
    })
}

#[api(
    input: {
        properties: {
            cluster: { schema: CEPH_CLUSTER_ID_SCHEMA },
            osdid: { schema: CEPH_OSD_ID_SCHEMA },
        },
    },
    access: {
        description: "Requires System.Modify on the remotes of all Proxmox VE members of the \
            cluster.",
        permission: &Permission::Anybody,
    },
)]
/// Mark an OSD in, so that Ceph places data on it again.
pub async fn osd_in(
    cluster: String,
    osdid: i64,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    set_osd_in(&Access::new(rpcenv, &app)?, &cluster, osdid, true).await
}

#[api(
    input: {
        properties: {
            cluster: { schema: CEPH_CLUSTER_ID_SCHEMA },
            osdid: { schema: CEPH_OSD_ID_SCHEMA },
        },
    },
    access: {
        description: "Requires System.Modify on the remotes of all Proxmox VE members of the \
            cluster.",
        permission: &Permission::Anybody,
    },
)]
/// Mark an OSD out, so that Ceph moves its data to other OSDs.
pub async fn osd_out(
    cluster: String,
    osdid: i64,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    set_osd_in(&Access::new(rpcenv, &app)?, &cluster, osdid, false).await
}

#[api(
    input: { properties: { cluster: { schema: CEPH_CLUSTER_ID_SCHEMA } } },
    returns: {
        type: Array,
        description: "Ceph monitors of the cluster.",
        items: { type: CephMon },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on at least one Proxmox VE member remote of the \
            cluster.",
    },
)]
/// List the cluster's Ceph monitors.
pub async fn list_mon(
    cluster: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<CephMon>, Error> {
    let conn = connect(&Access::new(rpcenv, &app)?, &cluster).await?;
    let node = conn
        .member
        .node
        .as_deref()
        .context("pve ceph member has no node")?;
    conn.client.list_ceph_mon(node).await.map_err(|err| {
        crate::remote_error::http_error(
            format_args!("ceph cluster {cluster}: failed to list monitors"),
            &Error::from(err),
        )
    })
}

#[api(
    input: { properties: { cluster: { schema: CEPH_CLUSTER_ID_SCHEMA } } },
    returns: {
        type: Array,
        description: "Ceph managers of the cluster.",
        items: { type: CephMgr },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on at least one Proxmox VE member remote of the \
            cluster.",
    },
)]
/// List the cluster's Ceph managers.
pub async fn list_mgr(
    cluster: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<CephMgr>, Error> {
    let conn = connect(&Access::new(rpcenv, &app)?, &cluster).await?;
    let node = conn
        .member
        .node
        .as_deref()
        .context("pve ceph member has no node")?;
    conn.client.list_ceph_mgr(node).await.map_err(|err| {
        crate::remote_error::http_error(
            format_args!("ceph cluster {cluster}: failed to list managers"),
            &Error::from(err),
        )
    })
}

#[api(
    input: { properties: { cluster: { schema: CEPH_CLUSTER_ID_SCHEMA } } },
    returns: {
        type: Array,
        description: "Ceph metadata servers of the cluster.",
        items: { type: CephMds },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on at least one Proxmox VE member remote of the \
            cluster.",
    },
)]
/// List the cluster's Ceph metadata servers (MDS).
pub async fn list_mds(
    cluster: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<CephMds>, Error> {
    let conn = connect(&Access::new(rpcenv, &app)?, &cluster).await?;
    let node = conn
        .member
        .node
        .as_deref()
        .context("pve ceph member has no node")?;
    conn.client.list_ceph_mds(node).await.map_err(|err| {
        crate::remote_error::http_error(
            format_args!("ceph cluster {cluster}: failed to list metadata servers"),
            &Error::from(err),
        )
    })
}

#[api(
    input: { properties: { cluster: { schema: CEPH_CLUSTER_ID_SCHEMA } } },
    returns: {
        type: Array,
        description: "CephFS file systems of the cluster.",
        items: { type: CephFs },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on at least one Proxmox VE member remote of the \
            cluster.",
    },
)]
/// List the cluster's CephFS file systems.
pub async fn list_fs(
    cluster: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<CephFs>, Error> {
    let conn = connect(&Access::new(rpcenv, &app)?, &cluster).await?;
    let node = conn
        .member
        .node
        .as_deref()
        .context("pve ceph member has no node")?;
    conn.client.list_ceph_fs(node).await.map_err(|err| {
        crate::remote_error::http_error(
            format_args!("ceph cluster {cluster}: failed to list file systems"),
            &Error::from(err),
        )
    })
}

#[api(
    input: { properties: { cluster: { schema: CEPH_CLUSTER_ID_SCHEMA } } },
    returns: {
        type: Array,
        description: "Ceph pools of the cluster.",
        items: { type: CephPool },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on at least one Proxmox VE member remote of the \
            cluster.",
    },
)]
/// List the cluster's Ceph pools.
pub async fn list_pools(
    cluster: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<CephPool>, Error> {
    let conn = connect(&Access::new(rpcenv, &app)?, &cluster).await?;
    let node = conn
        .member
        .node
        .as_deref()
        .context("pve ceph member has no node")?;
    conn.client.list_ceph_pools(node).await.map_err(|err| {
        crate::remote_error::http_error(
            format_args!("ceph cluster {cluster}: failed to list pools"),
            &Error::from(err),
        )
    })
}

#[api(
    input: { properties: { cluster: { schema: CEPH_CLUSTER_ID_SCHEMA } } },
    returns: { type: Object, description: "Ceph CRUSH/OSD tree.", properties: {} },
    access: {
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on at least one Proxmox VE member remote of the \
            cluster.",
    },
)]
/// The cluster's OSD (CRUSH) tree.
pub async fn get_osd_tree(
    cluster: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Value, Error> {
    let conn = connect(&Access::new(rpcenv, &app)?, &cluster).await?;
    let node = conn
        .member
        .node
        .as_deref()
        .context("pve ceph member has no node")?;
    conn.client.get_ceph_osd_tree(node).await.map_err(|err| {
        crate::remote_error::http_error(
            format_args!("ceph cluster {cluster}: failed to read OSD tree"),
            &Error::from(err),
        )
    })
}

#[sortable]
const OSD_SUBDIRS: SubdirMap = &sorted!([
    ("in", &Router::new().post(&API_METHOD_OSD_IN)),
    ("out", &Router::new().post(&API_METHOD_OSD_OUT)),
]);

const OSD_ROUTER: Router = Router::new().match_all(
    "osdid",
    &Router::new()
        .get(&list_subdirs_api_method!(OSD_SUBDIRS))
        .subdirs(OSD_SUBDIRS),
);

#[sortable]
const CLUSTER_SUBDIRS: SubdirMap = &sorted!([
    (
        "flags",
        &Router::new()
            .get(&API_METHOD_LIST_FLAGS)
            .put(&API_METHOD_SET_FLAGS)
    ),
    ("fs", &Router::new().get(&API_METHOD_LIST_FS)),
    ("mds", &Router::new().get(&API_METHOD_LIST_MDS)),
    ("mgr", &Router::new().get(&API_METHOD_LIST_MGR)),
    ("mon", &Router::new().get(&API_METHOD_LIST_MON)),
    ("osd", &OSD_ROUTER),
    ("osd-tree", &Router::new().get(&API_METHOD_GET_OSD_TREE)),
    ("pools", &Router::new().get(&API_METHOD_LIST_POOLS)),
    ("status", &Router::new().get(&API_METHOD_GET_STATUS)),
    ("summary", &Router::new().get(&API_METHOD_GET_SUMMARY)),
]);

const CLUSTER_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(CLUSTER_SUBDIRS))
    .subdirs(CLUSTER_SUBDIRS);

pub const ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_CLUSTERS)
    .match_all("cluster", &CLUSTER_ROUTER);

#[cfg(test)]
mod tests {
    use proxmox_section_config::typed::ApiSectionDataEntry;

    use pdm_api_types::ceph::{CephMember, CephMemberKind};
    use pdm_api_types::views::ViewConfigEntry;

    use crate::views::View;

    use super::has_member_in_view;

    fn member(kind: CephMemberKind, remote: Option<&str>, node: Option<&str>) -> CephMember {
        CephMember {
            id: "fsid-member".into(),
            cluster: "fsid".into(),
            kind,
            remote: remote.map(String::from),
            node: node.map(String::from),
            address: None,
            fingerprint: None,
            authid: None,
            site: None,
        }
    }

    #[test]
    fn cluster_in_view() {
        let config = ViewConfigEntry::parse_section_config(
            "views.cfg",
            "
view: test
    include remote=a
    include resource-id=remote/b/node/b1
",
        )
        .unwrap();
        let ViewConfigEntry::View(config) = config.get("test").unwrap();
        let view = View::new(config.clone());

        let pve = |remote, node| member(CephMemberKind::Pve, Some(remote), Some(node));
        let cases = [
            (vec![pve("a", "a1")], true),
            (vec![pve("b", "b2")], false),
            (vec![pve("b", "b2"), pve("b", "b1")], true),
            (vec![pve("c", "c1")], false),
            (vec![member(CephMemberKind::Pve, Some("a"), None)], false),
            (
                vec![member(CephMemberKind::Standalone, None, Some("a1"))],
                false,
            ),
        ];
        for (members, expected) in cases {
            assert_eq!(has_member_in_view(&view, &members), expected, "{members:?}");
        }
    }
}
