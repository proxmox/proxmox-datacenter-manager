//! Forwarding Ceph operations to a cluster's PVE members.
//!
//! Reaches Ceph through the existing PVE client. Cluster-wide reads can go to any member;
//! [`connect_cluster`] connects to the remote of the first PVE member in the order the registry
//! provides them (sorted by id, so selection is deterministic) and picks the member node for
//! node-level calls from the cluster status of that remote, see [`usable_nodes`].

use std::sync::Arc;

use anyhow::{Context, Error, bail, format_err};
use http::StatusCode;

use pdm_api_types::ceph::{CephMember, CephMemberKind};
use pve_api_types::{ClusterNodeStatus, ClusterNodeStatusType};

use crate::connection::PveClient;

/// A PVE member of the cluster together with a client for its remote.
pub struct CephMemberClient {
    /// The member the client connects through (its `node` field is the target for node-level Ceph
    /// endpoints).
    pub member: CephMember,
    /// PVE client for the member's remote.
    pub client: Arc<PveClient>,
}

/// Connect to a PVE member of the cluster whose node is online, see [`usable_nodes`].
///
/// Takes the cluster's members as returned by the registry's `lookup_cluster` (i.e. already
/// access-checked and sorted), so callers cannot accidentally dispatch without having run the
/// access check. The remotes config is loaded once and the cluster status of the remote is read
/// once. Errors if the cluster has no PVE member we can reach.
pub async fn connect_cluster(members: &[CephMember]) -> Result<CephMemberClient, Error> {
    let first = connect_first(members)?;
    let remote = first.member.remote.as_deref().unwrap_or_default();
    let on_remote = || {
        members
            .iter()
            .filter(|m| m.kind == CephMemberKind::Pve && m.remote.as_deref() == Some(remote))
    };
    let nodes: Vec<&str> = on_remote().filter_map(|m| m.node.as_deref()).collect();
    let node = match first.client.cluster_status().await {
        Ok(status) => usable_nodes(remote, &nodes, Ok(&status))?[0],
        Err(err) => usable_nodes(remote, &nodes, Err(err))?[0],
    };
    let member = on_remote()
        .find(|m| m.node.as_deref() == Some(node))
        .cloned()
        .ok_or_else(|| format_err!("remote '{remote}' has no member node '{node}'"))?;
    Ok(CephMemberClient {
        member,
        client: first.client,
    })
}

/// Connect to the remote of the first PVE member a client can be built for, without a request.
fn connect_first(members: &[CephMember]) -> Result<CephMemberClient, Error> {
    let (remotes, _) = pdm_config::remotes::config()?;
    let mut last_err = None;
    for member in members {
        if member.kind != CephMemberKind::Pve {
            continue;
        }
        let Some(remote_id) = member.remote.as_deref() else {
            continue;
        };
        match crate::api::pve::get_remote(&remotes, remote_id).and_then(crate::api::pve::connect) {
            Ok(client) => {
                return Ok(CephMemberClient {
                    member: member.clone(),
                    client,
                });
            }
            Err(err) => last_err = Some(err),
        }
    }
    match last_err {
        Some(err) => Err(err),
        None => bail!("ceph cluster has no PVE member to connect through"),
    }
}

/// A client for cluster-level calls, such as the Ceph status and flags, which every node answers
/// for the whole cluster: for the remote of the first PVE member, without reading the cluster
/// status.
pub fn cluster_client(members: &[CephMember]) -> Result<Arc<PveClient>, Error> {
    Ok(connect_first(members)?.client)
}

/// The Ceph member nodes of `remote` to send node-level calls to, in the order of `nodes`.
///
/// `status` is the cluster status of the remote as the endpoint PDM reached answered it, which
/// proxies calls for other nodes to them. The order does not depend on that endpoint, so calls go
/// to the same node whichever endpoint answers. Only nodes the answer lists are used, as the
/// registry keeps nodes removed from the cluster. A quorate answer is trusted: the nodes it
/// reports online are used. A node without quorum does not know which nodes are online and shows
/// its own, possibly outdated view, so the other nodes are used. A node outside a cluster answers
/// for itself.
fn dispatch_nodes<'a>(
    remote: &str,
    nodes: &[&'a str],
    status: &[ClusterNodeStatus],
) -> Result<Vec<&'a str>, Error> {
    let node_entries = || {
        status
            .iter()
            .filter(|entry| entry.ty == ClusterNodeStatusType::Node)
    };
    let listed = |node: &str| node_entries().any(|entry| entry.name == node);
    let answering = node_entries()
        .find(|entry| entry.local == Some(true))
        .map(|entry| entry.name.as_str());
    let is_answering = |node: &str| Some(node) == answering;
    let quorate = status
        .iter()
        .find(|entry| entry.ty == ClusterNodeStatusType::Cluster)
        .map(|cluster| cluster.quorate == Some(true));

    let usable: Vec<&str> = match quorate {
        None => nodes.iter().copied().filter(|n| is_answering(n)).collect(),
        Some(false) => {
            let others: Vec<&str> = nodes
                .iter()
                .copied()
                .filter(|n| listed(n) && !is_answering(n))
                .collect();
            if others.is_empty() {
                bail!(
                    "node '{}' of remote '{remote}' has no quorum, and the Ceph cluster has no \
                     other node on that remote",
                    answering.unwrap_or_default()
                );
            }
            others
        }
        Some(true) => {
            let online = |node: &str| {
                node_entries().any(|entry| entry.name == node && entry.online == Some(true))
            };
            nodes.iter().copied().filter(|n| online(n)).collect()
        }
    };
    if usable.is_empty() {
        bail!("remote '{remote}' has no node of the Ceph cluster online");
    }
    Ok(usable)
}

/// The Ceph member nodes of `remote` to send node-level calls to, in the order to try them, by the
/// result of reading the cluster status through the endpoint PDM reached, see [`dispatch_nodes`].
///
/// If the remote refused that read, as its API token lacks `Sys.Audit` on `/`, or the answering
/// node failed with a server error, all `nodes` are used in their order, as without the read. A
/// failed connection, for which every endpoint of the remote was tried, gives no such fallback, nor
/// does an answer without quorum or without an online node.
fn usable_nodes<'a>(
    remote: &str,
    nodes: &[&'a str],
    status: Result<&[ClusterNodeStatus], proxmox_client::Error>,
) -> Result<Vec<&'a str>, Error> {
    if nodes.is_empty() {
        bail!("the Ceph cluster has no node on remote '{remote}'");
    }
    match status {
        Ok(status) => dispatch_nodes(remote, nodes, status),
        Err(proxmox_client::Error::Api(code, _))
            if code == StatusCode::FORBIDDEN || code.is_server_error() =>
        {
            Ok(nodes.to_vec())
        }
        Err(err) => {
            Err(err).with_context(|| format!("cannot read the cluster status of remote '{remote}'"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(value: serde_json::Value) -> Vec<ClusterNodeStatus> {
        serde_json::from_value(value).unwrap()
    }

    /// The status of a three-node cluster as `local` answers it, listing `online` as online.
    fn cluster(quorate: bool, local: &str, online: &[&str]) -> Vec<ClusterNodeStatus> {
        let mut entries = vec![serde_json::json!({
            "type": "cluster", "id": "cluster", "name": "site-b", "nodes": 3, "version": 3,
            "quorate": quorate as i64,
        })];
        for (id, node) in ["pve-b1", "pve-b2", "pve-b3"].into_iter().enumerate() {
            entries.push(serde_json::json!({
                "type": "node", "id": format!("node/{node}"), "name": node, "nodeid": id + 1,
                "ip": format!("10.0.0.{}", id + 1), "level": "",
                "local": (node == local) as i64, "online": online.contains(&node) as i64,
            }));
        }
        status(serde_json::Value::Array(entries))
    }

    const MEMBERS: &[&str] = &["pve-b1", "pve-b2", "pve-b3"];

    #[test]
    fn quorate_answer_keeps_the_member_order() {
        // calls do not move with the endpoint that answers
        for local in MEMBERS {
            let all = cluster(true, local, MEMBERS);
            assert_eq!(dispatch_nodes("site-b", MEMBERS, &all).unwrap(), MEMBERS);
        }
    }

    #[test]
    fn quorate_answer_skips_offline_nodes() {
        let first_lost = cluster(true, "pve-b3", &["pve-b2", "pve-b3"]);
        assert_eq!(
            dispatch_nodes("site-b", MEMBERS, &first_lost).unwrap(),
            ["pve-b2", "pve-b3"]
        );
    }

    #[test]
    fn quorate_answer_of_a_node_outside_the_ceph_cluster() {
        let first_lost = cluster(true, "pve-b3", &["pve-b2", "pve-b3"]);
        assert_eq!(
            dispatch_nodes("site-b", &["pve-b1", "pve-b2"], &first_lost).unwrap(),
            ["pve-b2"]
        );
    }

    #[test]
    fn quorate_answer_without_an_online_member_fails() {
        let members_lost = cluster(true, "pve-b3", &["pve-b3"]);
        let err = dispatch_nodes("site-b", &["pve-b1", "pve-b2"], &members_lost).unwrap_err();
        assert_eq!(
            err.to_string(),
            "remote 'site-b' has no node of the Ceph cluster online"
        );
    }

    #[test]
    fn answer_without_quorum_uses_the_other_nodes() {
        // a node without quorum reports the other nodes as offline
        let partitioned = cluster(false, "pve-b1", &["pve-b1"]);
        assert_eq!(
            dispatch_nodes("site-b", MEMBERS, &partitioned).unwrap(),
            ["pve-b2", "pve-b3"]
        );
        let err = dispatch_nodes("site-b", &["pve-b1"], &partitioned).unwrap_err();
        assert_eq!(
            err.to_string(),
            "node 'pve-b1' of remote 'site-b' has no quorum, and the Ceph cluster has no other \
             node on that remote"
        );
        // the registry keeps nodes removed from the cluster, which the answer does not list
        assert_eq!(
            dispatch_nodes("site-b", &["pve-b0", "pve-b1", "pve-b3"], &partitioned).unwrap(),
            ["pve-b3"]
        );
        let err = dispatch_nodes("site-b", &["pve-b0", "pve-b1"], &partitioned).unwrap_err();
        assert_eq!(
            err.to_string(),
            "node 'pve-b1' of remote 'site-b' has no quorum, and the Ceph cluster has no other \
             node on that remote"
        );
    }

    #[test]
    fn standalone_node_answers_for_itself() {
        let standalone = status(serde_json::json!([{
            "type": "node", "id": "node/pve-c1", "name": "pve-c1", "nodeid": 0, "local": 1,
            "online": 1, "ip": "10.0.1.1", "level": "",
        }]));
        assert_eq!(
            dispatch_nodes("site-c", &["pve-c1"], &standalone).unwrap(),
            ["pve-c1"]
        );
        let err = dispatch_nodes("site-c", &["pve-c2"], &standalone).unwrap_err();
        assert_eq!(
            err.to_string(),
            "remote 'site-c' has no node of the Ceph cluster online"
        );
    }

    #[test]
    fn remote_without_member_nodes_fails() {
        let all = cluster(true, "pve-b1", MEMBERS);
        let err = usable_nodes("site-b", &[], Ok(&all)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the Ceph cluster has no node on remote 'site-b'"
        );
    }

    #[test]
    fn refused_or_failed_status_read_uses_the_member_order() {
        let refused = || {
            proxmox_client::Error::Api(
                StatusCode::FORBIDDEN,
                "Permission check failed (/, Sys.Audit)".into(),
            )
        };
        let failed = proxmox_client::Error::Api(StatusCode::INTERNAL_SERVER_ERROR, "failed".into());
        for err in [refused(), failed] {
            assert_eq!(usable_nodes("site-b", MEMBERS, Err(err)).unwrap(), MEMBERS);
        }
        let err = usable_nodes("site-b", &[], Err(refused())).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the Ceph cluster has no node on remote 'site-b'"
        );
        // not after an answer
        let partitioned = cluster(false, "pve-b1", &["pve-b1"]);
        assert!(usable_nodes("site-b", &["pve-b1"], Ok(&partitioned)).is_err());
        let none_online = cluster(true, "pve-b3", &["pve-b3"]);
        assert!(usable_nodes("site-b", &["pve-b1", "pve-b2"], Ok(&none_online)).is_err());
    }

    #[test]
    fn other_status_read_failures_fail_with_their_cause() {
        let unreachable =
            proxmox_client::Error::Connect(Box::new(std::io::Error::other("connection refused")));
        let err = usable_nodes("site-b", MEMBERS, Err(unreachable)).unwrap_err();
        assert_eq!(
            crate::remote_error::describe_error(&err),
            "cannot read the cluster status of remote 'site-b': connection to the remote failed - \
             connection refused"
        );
        assert_eq!(
            crate::remote_error::classify_error(&err),
            Some(crate::remote_error::FailureKind::Connect)
        );
        for (client_err, expected_kind) in [
            (
                proxmox_client::Error::Unauthorized,
                crate::remote_error::FailureKind::Rejected,
            ),
            (
                proxmox_client::Error::Api(StatusCode::BAD_REQUEST, "bad request".into()),
                crate::remote_error::FailureKind::Remote,
            ),
        ] {
            let err = usable_nodes("site-b", MEMBERS, Err(client_err)).unwrap_err();
            assert_eq!(
                crate::remote_error::classify_error(&err),
                Some(expected_kind)
            );
        }
    }
}
