//! Forwarding Ceph operations to a cluster's PVE members.
//!
//! Reaches Ceph through the existing PVE client. Cluster-wide reads can go to any member;
//! [`connect_cluster`] connects to the remote of the first PVE member in the order the registry
//! provides them (sorted by id, so selection is deterministic) and picks the member node for
//! node-level calls from the cluster status of that remote, see [`usable_nodes`].

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Error, bail, format_err};
use http::StatusCode;

use pdm_api_types::ceph::{CephCluster, CephMember, CephMemberKind};
use proxmox_router::HttpError;
use pve_api_types::{ClusterNodeIndexResponseStatus, ClusterNodeStatus, ClusterNodeStatusType};

use crate::connection::PveClient;
use crate::remote_error::{self, FailureKind};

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
        if remotes
            .get(remote_id)
            .is_some_and(|remote| remote.is_disabled())
        {
            continue;
        }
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

/// Connect to a PVE member of the cluster for a change.
///
/// The registry is only updated by the detection sweep, and a change request carries no fsid, so
/// the remote of a member could by now serve another Ceph cluster, for example after Ceph was
/// purged and set up again. A member is therefore only used if its remote reports the fsid of the
/// cluster, and a remote that reports another one refuses the change.
///
/// A change with `node_bound` set goes to the node of the member, which Proxmox VE forwards it to,
/// so [`dispatch_nodes`] picks an online member node via `/cluster/status` (falling back to
/// `/nodes` on `403`, requiring an `online` node and never falling back to member order if
/// unknown). Errors returned from here mean that no change was sent.
pub async fn connect_for_change(
    cluster: &CephCluster,
    members: &[CephMember],
    node_bound: bool,
) -> Result<CephMemberClient, Error> {
    let (remotes, _) = pdm_config::remotes::config()?;
    connect_for_change_with(&cluster.id, members, node_bound, |remote| {
        crate::api::pve::get_remote(&remotes, remote).and_then(crate::api::pve::connect)
    })
    .await
}

async fn connect_for_change_with(
    fsid: &str,
    members: &[CephMember],
    node_bound: bool,
    connect: impl Fn(&str) -> Result<Arc<PveClient>, Error>,
) -> Result<CephMemberClient, Error> {
    let mut seen_remotes: HashSet<&str> = HashSet::new();
    let mut errors = Vec::new();
    let mut remote_kinds = Vec::new();

    for member in members {
        let (CephMemberKind::Pve, Some(remote)) = (member.kind, member.remote.as_deref()) else {
            continue;
        };
        if !seen_remotes.insert(remote) {
            continue;
        }

        let client = match connect(remote) {
            Ok(client) => client,
            Err(err) => {
                if let Some(kind) = remote_error::classify_error(&err) {
                    remote_kinds.push(kind);
                }
                errors.push(format!(
                    "remote '{remote}': {}",
                    remote_error::describe_error(&err)
                ));
                continue;
            }
        };

        match client.cluster_ceph_status().await {
            Ok(status) => match status["fsid"].as_str() {
                Some(found) if found == fsid => {}
                Some(found) => bail!("remote '{remote}' serves ceph cluster {found}, not {fsid}"),
                None => bail!("remote '{remote}' serves no ceph cluster anymore"),
            },
            Err(err) => {
                remote_kinds.push(remote_error::classify(&err));
                errors.push(format!(
                    "remote '{remote}': {}",
                    remote_error::describe(&err)
                ));
                continue;
            }
        }

        if !node_bound {
            return Ok(CephMemberClient {
                member: member.clone(),
                client,
            });
        }

        let on_remote = || {
            members
                .iter()
                .filter(|m| m.kind == CephMemberKind::Pve && m.remote.as_deref() == Some(remote))
        };
        let nodes: Vec<&str> = on_remote().filter_map(|m| m.node.as_deref()).collect();
        match resolve_change_nodes(remote, &nodes, client.as_ref()).await {
            Ok(usable) => {
                let node = usable[0];
                let chosen = on_remote()
                    .find(|m| m.node.as_deref() == Some(node))
                    .cloned()
                    .ok_or_else(|| format_err!("remote '{remote}' has no member node '{node}'"))?;
                return Ok(CephMemberClient {
                    member: chosen,
                    client,
                });
            }
            Err((kind, msg)) => {
                if let Some(kind) = kind {
                    remote_kinds.push(kind);
                }
                errors.push(msg);
            }
        }
    }

    Err(change_connection_error(fsid, errors, remote_kinds))
}

async fn resolve_change_nodes<'a>(
    remote: &str,
    nodes: &[&'a str],
    client: &PveClient,
) -> Result<Vec<&'a str>, (Option<FailureKind>, String)> {
    if nodes.is_empty() {
        return Err((
            None,
            format!("the Ceph cluster has no node on remote '{remote}'"),
        ));
    }
    match client.cluster_status().await {
        Ok(status) => dispatch_nodes(remote, nodes, &status).map_err(|err| (None, err.to_string())),
        Err(proxmox_client::Error::Api(StatusCode::FORBIDDEN, _)) => {
            match client.list_nodes().await {
                Ok(listed) => {
                    let online: Vec<&'a str> = nodes
                        .iter()
                        .copied()
                        .filter(|node| {
                            listed.iter().any(|entry| {
                                entry.node == *node
                                    && entry.status == ClusterNodeIndexResponseStatus::Online
                            })
                        })
                        .collect();
                    if online.is_empty() {
                        Err((
                            None,
                            format!("remote '{remote}' has no node of the Ceph cluster online"),
                        ))
                    } else {
                        Ok(online)
                    }
                }
                Err(err) => Err((
                    Some(remote_error::classify(&err)),
                    format!(
                        "cannot list the nodes of remote '{remote}': {}",
                        remote_error::describe(&err)
                    ),
                )),
            }
        }
        Err(err) => Err((
            Some(remote_error::classify(&err)),
            format!(
                "cannot read the cluster status of remote '{remote}': {}",
                remote_error::describe(&err)
            ),
        )),
    }
}

fn change_connection_error(
    fsid: &str,
    errors: Vec<String>,
    remote_kinds: Vec<FailureKind>,
) -> Error {
    if errors.is_empty() {
        return format_err!("ceph cluster {fsid} has no PVE member to send the change through");
    }

    let error_count = errors.len();
    let message = format!(
        "no member of ceph cluster {fsid} can take the change - {}",
        errors.join(", ")
    );

    if error_count == 1 && remote_kinds.len() == 1 {
        let status = remote_kinds[0].status();
        if status != StatusCode::BAD_REQUEST {
            return HttpError::new(status, message).into();
        }
        return Error::msg(message);
    }
    if !remote_kinds.is_empty()
        && remote_kinds.len() == error_count
        && remote_kinds
            .iter()
            .all(|kind| *kind == FailureKind::TimedOut)
    {
        return HttpError::new(StatusCode::GATEWAY_TIMEOUT, message).into();
    }
    if remote_kinds.iter().any(|kind| {
        matches!(
            kind.status(),
            StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT
        )
    }) {
        return HttpError::new(StatusCode::BAD_GATEWAY, message).into();
    }
    Error::msg(message)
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

    /// Builds `/cluster/status` JSON entries for `names`, marking `local` and `online` nodes.
    fn cluster_json(
        name: &str,
        names: &[&str],
        quorate: bool,
        local: &str,
        online: &[&str],
    ) -> serde_json::Value {
        let mut entries = vec![serde_json::json!({
            "type": "cluster", "id": "cluster", "name": name, "nodes": names.len(), "version": 3,
            "quorate": quorate as i64,
        })];
        for (id, node) in names.iter().enumerate() {
            entries.push(serde_json::json!({
                "type": "node", "id": format!("node/{node}"), "name": node, "nodeid": id + 1,
                "ip": format!("10.0.0.{}", id + 1), "level": "",
                "local": (*node == local) as i64, "online": online.contains(node) as i64,
            }));
        }
        serde_json::Value::Array(entries)
    }

    /// The status of a three-node cluster as `local` answers it, listing `online` as online.
    fn cluster(quorate: bool, local: &str, online: &[&str]) -> Vec<ClusterNodeStatus> {
        status(cluster_json("site-b", MEMBERS, quorate, local, online))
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

    struct FakeChangeRemote {
        ceph_status: Result<Option<&'static str>, fn() -> proxmox_client::Error>,
        cluster_status: Option<Result<serde_json::Value, fn() -> proxmox_client::Error>>,
        nodes: Option<Result<serde_json::Value, fn() -> proxmox_client::Error>>,
    }

    impl FakeChangeRemote {
        fn serves(fsid: &'static str) -> Self {
            Self {
                ceph_status: Ok(Some(fsid)),
                cluster_status: None,
                nodes: None,
            }
        }

        fn with_ceph(
            ceph_status: Result<Option<&'static str>, fn() -> proxmox_client::Error>,
        ) -> Self {
            Self {
                ceph_status,
                cluster_status: None,
                nodes: None,
            }
        }

        fn online_nodes(fsid: &'static str, names: &[&str], online: &[&str]) -> Self {
            Self {
                ceph_status: Ok(Some(fsid)),
                cluster_status: Some(Ok(cluster_json("r1", names, true, names[0], online))),
                nodes: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl pve_api_types::client::PveClient for FakeChangeRemote {
        async fn cluster_ceph_status(&self) -> Result<serde_json::Value, proxmox_client::Error> {
            match self.ceph_status {
                Ok(fsid) => Ok(serde_json::json!({ "fsid": fsid })),
                Err(mk_err) => Err(mk_err()),
            }
        }

        async fn cluster_status(&self) -> Result<Vec<ClusterNodeStatus>, proxmox_client::Error> {
            match &self.cluster_status {
                Some(Ok(entries)) => Ok(status(entries.clone())),
                Some(Err(mk_err)) => Err(mk_err()),
                None => Err(proxmox_client::Error::Client("timed out".into())),
            }
        }

        async fn list_nodes(
            &self,
        ) -> Result<Vec<pve_api_types::ClusterNodeIndexResponse>, proxmox_client::Error> {
            match &self.nodes {
                Some(Ok(entries)) => Ok(serde_json::from_value(entries.clone()).unwrap()),
                Some(Err(mk_err)) => Err(mk_err()),
                None => Err(proxmox_client::Error::Client("timed out".into())),
            }
        }
    }

    fn member(remote: &str, node: &str) -> CephMember {
        CephMember {
            id: format!("A-{node}"),
            cluster: "A".into(),
            kind: CephMemberKind::Pve,
            remote: Some(remote.into()),
            node: Some(node.into()),
            address: None,
            fingerprint: None,
            authid: None,
            site: None,
        }
    }

    fn forbidden_err() -> proxmox_client::Error {
        proxmox_client::Error::Api(
            StatusCode::FORBIDDEN,
            "Permission check failed (/, Sys.Audit)".into(),
        )
    }

    fn internal_err() -> proxmox_client::Error {
        proxmox_client::Error::Api(StatusCode::INTERNAL_SERVER_ERROR, "failed".into())
    }

    fn conn_refused() -> proxmox_client::Error {
        proxmox_client::Error::Connect(Box::new(std::io::Error::other("connection refused")))
    }

    fn timed_out() -> proxmox_client::Error {
        proxmox_client::Error::Client(Box::new(std::io::Error::from(std::io::ErrorKind::TimedOut)))
    }

    fn not_implemented() -> proxmox_client::Error {
        proxmox_client::Error::Api(StatusCode::NOT_IMPLEMENTED, "not implemented".into())
    }

    async fn run_change(
        node_bound: bool,
        members: &[CephMember],
        remotes: Vec<(&str, FakeChangeRemote)>,
    ) -> Result<CephMemberClient, Error> {
        let remotes: std::collections::HashMap<String, Arc<PveClient>> = remotes
            .into_iter()
            .map(|(name, remote)| (name.to_string(), Arc::new(remote) as Arc<PveClient>))
            .collect();
        connect_for_change_with("A", members, node_bound, |name| {
            remotes
                .get(name)
                .cloned()
                .ok_or_else(|| format_err!("no such remote '{name}'"))
        })
        .await
    }

    #[tokio::test]
    async fn changes_go_to_a_remote_serving_the_cluster() {
        let members = [member("r1", "n1"), member("r2", "n2")];

        let conn = run_change(
            false,
            &members,
            vec![
                ("r1", FakeChangeRemote::serves("A")),
                ("r2", FakeChangeRemote::serves("A")),
            ],
        )
        .await
        .unwrap();
        assert_eq!(conn.member.node.as_deref(), Some("n1"));

        let conn = run_change(
            false,
            &members,
            vec![
                ("r1", FakeChangeRemote::with_ceph(Err(conn_refused))),
                ("r2", FakeChangeRemote::serves("A")),
            ],
        )
        .await
        .unwrap();
        assert_eq!(conn.member.node.as_deref(), Some("n2"));

        // registered cluster A, but the remote now serves B: refuse instead of changing B
        let err = run_change(
            false,
            &members,
            vec![
                ("r1", FakeChangeRemote::serves("B")),
                ("r2", FakeChangeRemote::serves("A")),
            ],
        )
        .await
        .err()
        .unwrap();
        assert!(err.to_string().contains("serves ceph cluster B"), "{err}");

        // even with a valid r2 behind it, a remote serving no cluster anymore refuses at once
        let err = run_change(
            false,
            &members,
            vec![
                ("r1", FakeChangeRemote::with_ceph(Ok(None))),
                ("r2", FakeChangeRemote::serves("A")),
            ],
        )
        .await
        .err()
        .unwrap();
        assert!(
            err.to_string().contains("serves no ceph cluster anymore"),
            "{err}"
        );

        let err = run_change(false, &[], vec![]).await.err().unwrap();
        assert!(err.to_string().contains("no PVE member"), "{err}");

        let err = run_change(
            false,
            &members,
            vec![("r1", FakeChangeRemote::with_ceph(Err(conn_refused)))],
        )
        .await
        .err()
        .unwrap()
        .downcast::<HttpError>()
        .unwrap();
        assert_eq!(err.code, StatusCode::BAD_GATEWAY);

        let err = run_change(
            false,
            &[member("r1", "n1")],
            vec![("r1", FakeChangeRemote::with_ceph(Err(not_implemented)))],
        )
        .await
        .err()
        .unwrap()
        .downcast::<HttpError>()
        .unwrap();
        assert_eq!(err.code, StatusCode::NOT_IMPLEMENTED);

        let err = connect_for_change_with("A", &members, false, |_| Err(Error::new(timed_out())))
            .await
            .err()
            .unwrap()
            .downcast::<HttpError>()
            .unwrap();
        assert_eq!(err.code, StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test]
    async fn node_bound_changes_require_online_member_node() {
        let members = [member("r1", "n1"), member("r1", "n2"), member("r1", "n3")];

        // Skips offline n1 and picks online n2.
        let r1_n1_down = FakeChangeRemote::online_nodes("A", &["n1", "n2", "n3"], &["n2", "n3"]);
        let conn = run_change(true, &members, vec![("r1", r1_n1_down)])
            .await
            .unwrap();
        assert_eq!(conn.member.node.as_deref(), Some("n2"));

        // 403 on /cluster/status uses /nodes and picks online n2.
        let status_403 = FakeChangeRemote {
            ceph_status: Ok(Some("A")),
            cluster_status: Some(Err(forbidden_err)),
            nodes: Some(Ok(serde_json::json!([
                { "node": "n1", "status": "offline" },
                { "node": "n2", "status": "online" },
                { "node": "n3", "status": "online" },
            ]))),
        };
        let conn = run_change(true, &members, vec![("r1", status_403)])
            .await
            .unwrap();
        assert_eq!(conn.member.node.as_deref(), Some("n2"));

        // Unknown node states on /nodes do not fall back for changes: skip to next remote.
        let r1_unknown = FakeChangeRemote {
            ceph_status: Ok(Some("A")),
            cluster_status: Some(Err(forbidden_err)),
            nodes: Some(Ok(serde_json::json!([
                { "node": "n1", "status": "unknown" },
            ]))),
        };
        let conn = run_change(
            true,
            &[member("r1", "n1"), member("r2", "n2")],
            vec![
                ("r1", r1_unknown),
                ("r2", FakeChangeRemote::online_nodes("A", &["n2"], &["n2"])),
            ],
        )
        .await
        .unwrap();
        assert_eq!(conn.member.remote.as_deref(), Some("r2"));

        // All nodes offline refuses without falling back to member order.
        let all_down = FakeChangeRemote::online_nodes("A", &["n1", "n2", "n3"], &[]);
        let err = run_change(true, &members, vec![("r1", all_down)])
            .await
            .err()
            .unwrap();
        assert!(err.downcast_ref::<HttpError>().is_none(), "{err}");
        assert!(
            err.to_string()
                .contains("has no node of the Ceph cluster online"),
            "{err}"
        );

        // 403 on /cluster/status with failing /nodes preserves typed error and does not guess.
        let unlisted = FakeChangeRemote {
            ceph_status: Ok(Some("A")),
            cluster_status: Some(Err(forbidden_err)),
            nodes: None,
        };
        let err = run_change(true, &members, vec![("r1", unlisted)])
            .await
            .err()
            .unwrap();
        assert_eq!(
            err.to_string(),
            "no member of ceph cluster A can take the change - cannot list the nodes of remote \
             'r1': request to the remote failed - timed out"
        );
        assert_eq!(
            err.downcast_ref::<HttpError>().map(|e| e.code),
            Some(StatusCode::BAD_GATEWAY)
        );

        // 500 on /cluster/status skips r1 rather than guessing a node.
        let r1_500 = FakeChangeRemote {
            ceph_status: Ok(Some("A")),
            cluster_status: Some(Err(internal_err)),
            nodes: None,
        };
        let conn = run_change(
            true,
            &[member("r1", "n1"), member("r2", "n2")],
            vec![
                ("r1", r1_500),
                ("r2", FakeChangeRemote::online_nodes("A", &["n2"], &["n2"])),
            ],
        )
        .await
        .unwrap();
        assert_eq!(conn.member.remote.as_deref(), Some("r2"));

        let err = run_change(
            true,
            &[member("r1", "n1")],
            vec![(
                "r1",
                FakeChangeRemote {
                    ceph_status: Ok(Some("A")),
                    cluster_status: Some(Err(internal_err)),
                    nodes: None,
                },
            )],
        )
        .await
        .err()
        .unwrap();
        assert_eq!(
            err.to_string(),
            "no member of ceph cluster A can take the change - cannot read the cluster status of \
             remote 'r1': the remote reported an error - failed"
        );
    }
}
