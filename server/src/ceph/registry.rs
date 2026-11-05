//! Access-checked view over the Ceph cluster registry (`ceph-clusters.cfg`).
//!
//! Access is derived from the underlying PVE remote (see [`super`] module docs): a member is
//! accessible when the caller holds the required privilege on `/resource/<remote>` itself - the
//! same check the resource list uses to decide remote visibility, so "if you can see the remote you
//! can see its Ceph" holds - and a cluster is accessible when at least one of its members is. The
//! privilege is a parameter so the same checks back both read (`Resource.Audit`) and write
//! (`System.Modify`) flows; [`check_cluster_access`], [`check_member_access`] and
//! [`lookup_cluster_for_change`] are the only places that map a cluster or member to a privilege
//! check.
//!
//! Known limitation: a Ceph cluster can span several PVE remotes, and cluster-wide reads
//! (`ceph status`, mon/osd lists) describe the whole cluster. A caller who can audit one member's
//! remote therefore sees cluster-wide state that includes nodes on remotes they cannot audit; reads
//! are not filtered per member. Changes like OSD flags affect the whole cluster, and with it the
//! guests on all its remotes, so they need the privilege on the remotes of all PVE members.

use anyhow::Error;

use proxmox_access_control::CachedUserInfo;
use proxmox_router::http_bail;

use pdm_api_types::ceph::{CephCluster, CephMember, CephMemberKind};
use pdm_api_types::{Authid, PRIV_RESOURCE_AUDIT, privs_to_priv_names};
use pdm_config::ceph::CephClustersConfig;

/// Whether the caller holds `privs` on the remote backing `member`.
///
/// Standalone members have no remote to derive access from, so they are inaccessible: there is no
/// `/ceph` ACL path to grant them directly.
fn member_accessible(
    user_info: &CachedUserInfo,
    auth_id: &Authid,
    member: &CephMember,
    privs: u64,
) -> bool {
    match (member.kind, member.remote.as_deref()) {
        (CephMemberKind::Pve, Some(remote)) => {
            user_info.lookup_privs(auth_id, &["resource", remote]) & privs != 0
        }
        _ => false,
    }
}

/// Whether the caller holds `privs` on at least one of the cluster's members.
pub fn cluster_accessible(
    user_info: &CachedUserInfo,
    auth_id: &Authid,
    config: &CephClustersConfig,
    cluster_id: &str,
    privs: u64,
) -> bool {
    config
        .members_of(cluster_id)
        .any(|member| member_accessible(user_info, auth_id, member, privs))
}

/// Enforce that the caller holds `privs` on the cluster (via any member's remote). `404` when the
/// cluster is unknown, `403` when it is not accessible.
pub fn check_cluster_access(
    auth_id: &Authid,
    config: &CephClustersConfig,
    cluster_id: &str,
    privs: u64,
) -> Result<(), Error> {
    if !config.clusters.contains_key(cluster_id) {
        http_bail!(NOT_FOUND, "no such ceph cluster {cluster_id:?}");
    }
    let user_info = CachedUserInfo::new()?;
    if !cluster_accessible(&user_info, auth_id, config, cluster_id, privs) {
        http_bail!(FORBIDDEN, "no access to ceph cluster {cluster_id:?}");
    }
    Ok(())
}

/// Enforce that the caller holds `privs` on the given member's remote.
pub fn check_member_access(auth_id: &Authid, member: &CephMember, privs: u64) -> Result<(), Error> {
    let user_info = CachedUserInfo::new()?;
    if !member_accessible(&user_info, auth_id, member, privs) {
        http_bail!(FORBIDDEN, "no access to ceph member {:?}", member.id);
    }
    Ok(())
}

/// Check that the caller has `privs` on every PVE member's remote (at least one PVE member must
/// exist) and explain which privilege on which remote(s) is missing when refused.
///
/// Standalone members have no remote to check and cannot dispatch changes, so they are skipped
/// here; a cluster with only standalone members is refused because at least one PVE member is
/// required. Remotes the caller cannot even audit (`Resource.Audit`) are not named individually,
/// nor is the cluster's display name shown without audit access on any member.
fn change_access_error(
    cluster: &CephCluster,
    members: &[CephMember],
    privs: u64,
    has_priv: impl Fn(&CephMember, u64) -> bool,
) -> Option<String> {
    let mut has_pve_member = false;
    let mut any_auditable = false;
    let mut all_missing_auditable = true;
    let mut missing_remotes: Vec<&str> = Vec::new();
    let mut all_allowed = true;

    for member in members
        .iter()
        .filter(|member| member.kind == CephMemberKind::Pve)
    {
        has_pve_member = true;
        let auditable = has_priv(member, PRIV_RESOURCE_AUDIT);
        if auditable {
            any_auditable = true;
        }
        if !has_priv(member, privs) {
            all_allowed = false;
            match member.remote.as_deref() {
                Some(remote) if auditable => {
                    if !missing_remotes.contains(&remote) {
                        missing_remotes.push(remote);
                    }
                }
                _ => {
                    all_missing_auditable = false;
                }
            }
        }
    }

    if has_pve_member && all_allowed {
        return None;
    }

    let priv_names = privs_to_priv_names(privs);
    let priv_label = if priv_names.is_empty() {
        "the required privilege".to_string()
    } else {
        priv_names.join(", ")
    };
    let cluster_label = match cluster.display_name.as_deref() {
        Some(name) if any_auditable && !name.is_empty() => format!("'{name}'"),
        _ => format!("{:?}", cluster.id),
    };

    if !has_pve_member {
        return Some(format!(
            "changing ceph cluster {cluster_label} requires {priv_label} on a PVE member remote, \
             but it has none"
        ));
    }

    if all_missing_auditable && !missing_remotes.is_empty() {
        missing_remotes.sort_unstable();
        let noun = if missing_remotes.len() == 1 {
            "remote"
        } else {
            "remotes"
        };
        let remotes = missing_remotes
            .iter()
            .map(|remote| format!("'{remote}'"))
            .collect::<Vec<_>>()
            .join(", ");
        return Some(format!(
            "changing ceph cluster {cluster_label} requires {priv_label} on {noun} {remotes}"
        ));
    }

    Some(format!(
        "changing ceph cluster {cluster_label} requires {priv_label} on all member remotes"
    ))
}

/// Look up a cluster and its members (sorted) for a change that affects the whole cluster,
/// enforcing `privs` on the remotes of all its PVE members. `404` when the cluster is unknown,
/// `403` when the caller lacks the privileges on any of them.
pub fn lookup_cluster_for_change(
    auth_id: &Authid,
    config: &CephClustersConfig,
    cluster_id: &str,
    privs: u64,
) -> Result<(CephCluster, Vec<CephMember>), Error> {
    let Some(cluster) = config.clusters.get(cluster_id) else {
        http_bail!(NOT_FOUND, "no such ceph cluster {cluster_id:?}");
    };
    let user_info = CachedUserInfo::new()?;
    let members = sorted_members(config, cluster_id);
    if let Some(msg) = change_access_error(cluster, &members, privs, |member, required| {
        member_accessible(&user_info, auth_id, member, required)
    }) {
        http_bail!(FORBIDDEN, "{msg}");
    }
    Ok((cluster.clone(), members))
}

/// Members of a cluster, cloned and sorted by id so dispatch and listing are deterministic (the
/// backing store is a `HashMap`).
fn sorted_members(config: &CephClustersConfig, cluster_id: &str) -> Vec<CephMember> {
    let mut members: Vec<CephMember> = config.members_of(cluster_id).cloned().collect();
    members.sort_by(|a, b| a.id.cmp(&b.id));
    members
}

/// Clusters the caller can access with `privs`, each paired with its members. Clusters and members
/// are sorted by id for deterministic output.
pub fn accessible_clusters(
    auth_id: &Authid,
    config: &CephClustersConfig,
    privs: u64,
) -> Result<Vec<(CephCluster, Vec<CephMember>)>, Error> {
    let user_info = CachedUserInfo::new()?;
    let mut out = Vec::new();
    for (id, cluster) in &config.clusters {
        if cluster_accessible(&user_info, auth_id, config, id, privs) {
            out.push((cluster.clone(), sorted_members(config, id)));
        }
    }
    out.sort_by(|a, b| a.0.id.cmp(&b.0.id));
    Ok(out)
}

/// Look up a single accessible cluster and its members (sorted), enforcing `privs`. `404`/`403` as
/// in [`check_cluster_access`].
pub fn lookup_cluster(
    auth_id: &Authid,
    config: &CephClustersConfig,
    cluster_id: &str,
    privs: u64,
) -> Result<(CephCluster, Vec<CephMember>), Error> {
    check_cluster_access(auth_id, config, cluster_id, privs)?;
    // check_cluster_access has confirmed the cluster exists.
    let cluster = config.clusters[cluster_id].clone();
    Ok((cluster, sorted_members(config, cluster_id)))
}

#[cfg(test)]
mod tests {
    use pdm_api_types::ceph::{CephCluster, CephMember, CephMemberKind};
    use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_SYS_MODIFY};

    use super::change_access_error;

    fn cluster(display_name: Option<&str>) -> CephCluster {
        CephCluster {
            id: "fsid".into(),
            display_name: display_name.map(String::from),
            public_network: None,
            cluster_network: None,
            stretch_mode: None,
            tiebreaker_mon: None,
            state: None,
            last_seen_missing: None,
            forgotten: None,
        }
    }

    fn member(kind: CephMemberKind, remote: Option<&str>) -> CephMember {
        CephMember {
            id: "fsid-member".into(),
            cluster: "fsid".into(),
            kind,
            remote: remote.map(String::from),
            node: None,
            address: None,
            fingerprint: None,
            authid: None,
            site: None,
        }
    }

    #[test]
    fn changes_need_all_pve_member_remotes() {
        let has_priv = |member: &CephMember, required: u64| match member.remote.as_deref() {
            Some("a") => required & (PRIV_SYS_MODIFY | PRIV_RESOURCE_AUDIT) != 0,
            Some("b") => required & PRIV_RESOURCE_AUDIT != 0,
            _ => false,
        };
        let pve = |remote| member(CephMemberKind::Pve, Some(remote));
        let standalone = member(CephMemberKind::Standalone, None);
        let prod = cluster(Some("prod"));

        // Allowed when every PVE member's remote grants the privilege.
        for members in [
            vec![pve("a")],
            vec![pve("a"), pve("a")],
            vec![pve("a"), standalone.clone()],
        ] {
            assert_eq!(
                change_access_error(&prod, &members, PRIV_SYS_MODIFY, has_priv),
                None,
                "{members:?}"
            );
        }

        // Single missing auditable remote names cluster display name, privilege and remote.
        assert_eq!(
            change_access_error(&prod, &[pve("a"), pve("b")], PRIV_SYS_MODIFY, has_priv).as_deref(),
            Some("changing ceph cluster 'prod' requires System.Modify on remote 'b'")
        );

        // Multiple missing auditable remotes are listed sorted and deduplicated.
        let audit_only = |_: &CephMember, required: u64| required & PRIV_RESOURCE_AUDIT != 0;
        assert_eq!(
            change_access_error(
                &prod,
                &[pve("b"), pve("a"), pve("b")],
                PRIV_SYS_MODIFY,
                audit_only
            )
            .as_deref(),
            Some("changing ceph cluster 'prod' requires System.Modify on remotes 'a', 'b'")
        );

        // Unauditable missing remotes fall back to "all member remotes" without leaking names.
        let hide_b = |member: &CephMember, required: u64| match member.remote.as_deref() {
            Some("a") => required & (PRIV_SYS_MODIFY | PRIV_RESOURCE_AUDIT) != 0,
            _ => false,
        };
        assert_eq!(
            change_access_error(&prod, &[pve("a"), pve("b")], PRIV_SYS_MODIFY, hide_b).as_deref(),
            Some("changing ceph cluster 'prod' requires System.Modify on all member remotes")
        );

        // Zero audit access on any member does not leak the cluster display name or remote names.
        assert_eq!(
            change_access_error(&prod, &[pve("a"), pve("b")], PRIV_SYS_MODIFY, |_, _| false)
                .as_deref(),
            Some("changing ceph cluster \"fsid\" requires System.Modify on all member remotes")
        );

        // PVE member without a remote name fails closed.
        assert_eq!(
            change_access_error(
                &prod,
                &[pve("a"), member(CephMemberKind::Pve, None)],
                PRIV_SYS_MODIFY,
                hide_b
            )
            .as_deref(),
            Some("changing ceph cluster 'prod' requires System.Modify on all member remotes")
        );

        // No PVE member fails closed.
        for members in [vec![standalone], vec![]] {
            assert_eq!(
                change_access_error(&prod, &members, PRIV_SYS_MODIFY, has_priv).as_deref(),
                Some(
                    "changing ceph cluster \"fsid\" requires System.Modify on a PVE member \
                     remote, but it has none"
                )
            );
        }
    }
}
