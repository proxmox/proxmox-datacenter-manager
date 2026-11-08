//! Cluster-wide bulk actions on the guests of a Proxmox VE remote.

use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::sync::Arc;

use anyhow::Error;
use http::StatusCode;

use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, list_subdirs_api_method,
};
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;

use pdm_api_types::remotes::REMOTE_ID_SCHEMA;
use pdm_api_types::{
    BULK_ACTION_GUESTS_SCHEMA, BULK_ACTION_MAX_WORKERS_SCHEMA, BULK_MIGRATE_ONLINE_SCHEMA,
    BULK_MIGRATE_WITH_LOCAL_DISKS_SCHEMA, BULK_SHUTDOWN_FORCE_STOP_SCHEMA,
    BULK_SHUTDOWN_TIMEOUT_SCHEMA, NODE_SCHEMA, PRIV_RESOURCE_MANAGE, PRIV_RESOURCE_MIGRATE,
    PRIV_RESOURCE_POWER_MANAGEMENT, RemoteUpid, privs_to_priv_names,
};
use pve_api_types::{
    BulkMigrateGuests, BulkShutdownGuests, BulkStartGuests, BulkSuspendGuests, ClusterResource,
    ClusterResourceKind, ClusterResourceType, PveUpid,
};

use crate::acl::Access;
use crate::connection::PveClient;
use crate::context::PdmApplication;

use super::{GuestDispatch, new_remote_upid};

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([("guest", &GUEST_ROUTER)]);

const GUEST_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(GUEST_SUBDIRS))
    .subdirs(GUEST_SUBDIRS);

#[sortable]
const GUEST_SUBDIRS: SubdirMap = &sorted!([
    ("hibernate", &Router::new().post(&API_METHOD_BULK_HIBERNATE)),
    ("migrate", &Router::new().post(&API_METHOD_BULK_MIGRATE)),
    ("shutdown", &Router::new().post(&API_METHOD_BULK_SHUTDOWN)),
    ("start", &Router::new().post(&API_METHOD_BULK_START)),
]);

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vms: { schema: BULK_ACTION_GUESTS_SCHEMA },
            "max-workers": {
                schema: BULK_ACTION_MAX_WORKERS_SCHEMA,
                optional: true,
            },
        },
    },
    returns: {
        type: RemoteUpid,
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires `Resource.PowerManagement` on every selected guest. Reading the task \
            log requires `Resource.Audit` on `/resource/{remote}/node/{node}` for the task's node.",
    },
)]
/// Start guests with the cluster-wide bulk start of Proxmox VE, also those not set to start at
/// boot, in the order of their startup settings. Templates and running guests are skipped, except
/// paused virtual machines which are resumed, while an already running container fails its step.
/// Requires `pve-manager 9.0.13` or newer on the remote.
async fn bulk_start(
    remote: String,
    vms: Vec<u32>,
    max_workers: Option<u8>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<RemoteUpid, Error> {
    run_bulk_action(
        &Access::new(rpcenv, &app)?,
        &remote,
        &vms,
        PRIV_RESOURCE_POWER_MANAGEMENT,
        None,
        |pve, vms| async move { pve.bulk_start_guests(start_params(vms, max_workers)).await },
    )
    .await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vms: { schema: BULK_ACTION_GUESTS_SCHEMA },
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
    returns: {
        type: RemoteUpid,
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires `Resource.PowerManagement` on every selected guest. Reading the task \
            log requires `Resource.Audit` on `/resource/{remote}/node/{node}` for the task's node.",
    },
)]
/// Shut down guests with the cluster-wide bulk shutdown of Proxmox VE in the reverse order of
/// their startup settings. Stopped guests and templates are skipped, and paused virtual machines
/// are skipped unless `force-stop` is enabled (`true` by default, matching Proxmox VE). Requires
/// `pve-manager 9.0.13` or newer on the remote.
async fn bulk_shutdown(
    remote: String,
    vms: Vec<u32>,
    force_stop: Option<bool>,
    timeout: Option<u16>,
    max_workers: Option<u8>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<RemoteUpid, Error> {
    run_bulk_action(
        &Access::new(rpcenv, &app)?,
        &remote,
        &vms,
        PRIV_RESOURCE_POWER_MANAGEMENT,
        None,
        |pve, vms| async move {
            let params = shutdown_params(vms, force_stop, timeout, max_workers);
            pve.bulk_shutdown_guests(params).await
        },
    )
    .await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vms: { schema: BULK_ACTION_GUESTS_SCHEMA },
            "max-workers": {
                schema: BULK_ACTION_MAX_WORKERS_SCHEMA,
                optional: true,
            },
        },
    },
    returns: {
        type: RemoteUpid,
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires `Resource.Manage` on every selected guest. Reading the task log \
            requires `Resource.Audit` on `/resource/{remote}/node/{node}` for the task's node.",
    },
)]
/// Hibernate virtual machines with the cluster-wide bulk suspend of Proxmox VE, which saves their
/// memory to disk and stops them. Containers and non-running guests are skipped, and HA-managed
/// virtual machines are refused. Requires `pve-manager 9.0.13` or newer on the remote.
async fn bulk_hibernate(
    remote: String,
    vms: Vec<u32>,
    max_workers: Option<u8>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<RemoteUpid, Error> {
    run_bulk_action(
        &Access::new(rpcenv, &app)?,
        &remote,
        &vms,
        PRIV_RESOURCE_MANAGE,
        None,
        |pve, vms| async move {
            pve.bulk_suspend_guests(hibernate_params(vms, max_workers))
                .await
        },
    )
    .await
}

fn start_params(vms: Vec<u32>, max_workers: Option<u8>) -> BulkStartGuests {
    BulkStartGuests {
        max_workers,
        vms: Some(vms),
        ..Default::default()
    }
}

fn shutdown_params(
    vms: Vec<u32>,
    force_stop: Option<bool>,
    timeout: Option<u16>,
    max_workers: Option<u8>,
) -> BulkShutdownGuests {
    BulkShutdownGuests {
        force_stop: Some(force_stop.unwrap_or(true)),
        max_workers,
        timeout: timeout.map(i64::from),
        vms: Some(vms),
        ..Default::default()
    }
}

/// Without `to-disk`, the cluster-wide bulk suspend pauses the virtual machines.
fn hibernate_params(vms: Vec<u32>, max_workers: Option<u8>) -> BulkSuspendGuests {
    BulkSuspendGuests {
        max_workers,
        to_disk: Some(true),
        vms: Some(vms),
        ..Default::default()
    }
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vms: { schema: BULK_ACTION_GUESTS_SCHEMA },
            target: { schema: NODE_SCHEMA },
            online: {
                schema: BULK_MIGRATE_ONLINE_SCHEMA,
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
    returns: {
        type: RemoteUpid,
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires `Resource.Migrate` on every selected guest. Reading the task log \
            requires `Resource.Audit` on `/resource/{remote}/node/{node}` for the task's node.",
    },
)]
/// Migrate guests within a Proxmox VE remote to `target` with the cluster-wide bulk migrate.
/// Guests already on `target` are skipped, and `online` triggers a restart migration for running
/// containers. Requires `pve-manager 9.0.13` or newer on the remote.
#[allow(clippy::too_many_arguments)]
async fn bulk_migrate(
    remote: String,
    vms: Vec<u32>,
    target: String,
    online: Option<bool>,
    with_local_disks: Option<bool>,
    max_workers: Option<u8>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<RemoteUpid, Error> {
    run_bulk_action(
        &Access::new(rpcenv, &app)?,
        &remote,
        &vms,
        PRIV_RESOURCE_MIGRATE,
        Some(&target),
        |pve, vms| {
            let params = migrate_params(vms, target.clone(), online, with_local_disks, max_workers);
            async move { pve.bulk_migrate_guests(params).await }
        },
    )
    .await
}

fn migrate_params(
    vms: Vec<u32>,
    target: String,
    online: Option<bool>,
    with_local_disks: Option<bool>,
    max_workers: Option<u8>,
) -> BulkMigrateGuests {
    BulkMigrateGuests {
        max_workers,
        maxworkers: None,
        online,
        target,
        vms: Some(vms),
        with_local_disks,
    }
}

fn ensure_target_node(
    remote: &str,
    target: &str,
    resources: &[ClusterResource],
) -> Result<(), Error> {
    let found = resources
        .iter()
        .any(|res| res.ty == ClusterResourceType::Node && res.node.as_deref() == Some(target));
    if !found {
        http_bail!(NOT_FOUND, "no such node '{target}' on remote '{remote}'");
    }
    Ok(())
}

fn check_guests(access: &Access, remote: &str, vms: &[u32], privilege: u64) -> Result<(), Error> {
    let denied = guests_lacking_privilege(remote, vms, privilege, |path| access.privs(path));
    if !denied.is_empty() {
        http_bail!(
            FORBIDDEN,
            "missing permissions '{}' on guests of remote '{remote}': {}",
            privs_to_priv_names(privilege).join("&"),
            join_vmids(&denied),
        );
    }
    Ok(())
}

/// Returns the guests on whose path `lookup_privs` lacks `privilege`, sorted.
fn guests_lacking_privilege(
    remote: &str,
    vms: &[u32],
    privilege: u64,
    lookup_privs: impl Fn(&[&str]) -> u64,
) -> Vec<u32> {
    vms.iter()
        .copied()
        .collect::<BTreeSet<u32>>()
        .into_iter()
        .filter(|vmid| {
            let path = ["resource", remote, "guest", &vmid.to_string()];
            lookup_privs(&path) & privilege != privilege
        })
        .collect()
}

/// Run the cluster-wide bulk action for `vms` after checking all exist on the remote, and track
/// the returned task.
async fn run_bulk_action<F, Fut>(
    access: &Access,
    remote: &str,
    vms: &[u32],
    privilege: u64,
    target: Option<&str>,
    call: F,
) -> Result<RemoteUpid, Error>
where
    F: FnOnce(Arc<PveClient>, Vec<u32>) -> Fut,
    Fut: Future<Output = Result<PveUpid, proxmox_client::Error>>,
{
    let authorize = |access: &Access| check_guests(access, remote, vms, privilege);
    let mut dispatch = GuestDispatch::connect(access, remote, authorize)?;
    let kind = target.is_none().then_some(ClusterResourceKind::Vm);
    let client = Arc::clone(&dispatch.client);
    let resources = dispatch.discover(client.cluster_resources(kind)).await??;
    if let Some(target) = target {
        ensure_target_node(remote, target, &resources)?;
    }
    let vms = existing_guests(remote, vms, &resources)?;
    let upid = map_bulk_result(remote, call(dispatch.client, vms).await)?;
    new_remote_upid(remote.to_string(), upid).await
}

fn map_bulk_result(
    remote: &str,
    started: Result<PveUpid, proxmox_client::Error>,
) -> Result<PveUpid, Error> {
    match started {
        Ok(upid) => Ok(upid),
        Err(proxmox_client::Error::Api(StatusCode::NOT_IMPLEMENTED, _)) => http_bail!(
            NOT_IMPLEMENTED,
            "cluster-wide bulk guest actions require pve-manager 9.0.13 or newer on remote \
             '{remote}'"
        ),
        Err(err) => Err(err.into()),
    }
}

/// Return the deduplicated, sorted guest IDs from `vms`, failing with `404` for guests not listed
/// by the remote.
fn existing_guests(
    remote: &str,
    vms: &[u32],
    resources: &[ClusterResource],
) -> Result<Vec<u32>, Error> {
    let existing: HashSet<u32> = resources.iter().filter_map(|res| res.vmid).collect();
    let unique: Vec<u32> = vms
        .iter()
        .copied()
        .collect::<BTreeSet<u32>>()
        .into_iter()
        .collect();
    let missing: Vec<u32> = unique
        .iter()
        .copied()
        .filter(|vmid| !existing.contains(vmid))
        .collect();
    if !missing.is_empty() {
        http_bail!(
            NOT_FOUND,
            "no such guest on remote '{remote}': {}",
            join_vmids(&missing)
        );
    }
    Ok(unique)
}

fn join_vmids(vms: &[u32]) -> String {
    vms.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use proxmox_access_control::acl::AclTree;
    use proxmox_router::HttpError;
    use serde_json::json;

    use pdm_api_types::Authid;

    use super::*;

    fn guest(vmid: u32, node: &str) -> ClusterResource {
        serde_json::from_value(json!({
            "id": format!("qemu/{vmid}"),
            "type": "qemu",
            "vmid": vmid,
            "node": node,
        }))
        .unwrap()
    }

    #[test]
    fn unknown_guests_are_rejected() {
        let resources = [guest(100, "b"), guest(101, "a"), guest(102, "b")];

        let vms = existing_guests("remote", &[102, 100, 101, 100], &resources).unwrap();
        assert_eq!(vms, [100, 101, 102]);

        let err = existing_guests("remote", &[104, 100, 103], &resources).unwrap_err();
        assert_eq!(
            err.to_string(),
            "no such guest on remote 'remote': 103, 104"
        );
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn privileges_are_checked_for_each_guest() {
        static ACCESS_CONTROL_CONFIG: pdm_api_types::AccessControlConfig =
            pdm_api_types::AccessControlConfig;
        // another test may have set it up already
        let _ = proxmox_access_control::init::init_access_config(&ACCESS_CONTROL_CONFIG);

        let user: Authid = "user@pdm".parse().unwrap();
        let mut acl = AclTree::new();
        acl.insert_user_role("/resource/remote/guest/100", &user, "Administrator", true);
        acl.insert_user_role("/resource/remote/guest/101", &user, "Auditor", true);
        acl.insert_user_role("/resource/other", &user, "Administrator", true);
        let lacking = |acl: &AclTree, vms: &[u32]| {
            guests_lacking_privilege("remote", vms, PRIV_RESOURCE_MANAGE, |path| {
                acl.lookup_privs(&user, path)
            })
        };
        assert_eq!(lacking(&acl, &[100]), Vec::<u32>::new());
        assert_eq!(lacking(&acl, &[102, 101, 100]), vec![101, 102]);

        // a privilege on the remote covers its guests, unless a guest has its own ACL entry
        acl.insert_user_role("/resource/remote", &user, "Administrator", true);
        acl.insert_user_role("/resource/remote/guest/103", &user, "NoAccess", true);
        assert_eq!(lacking(&acl, &[100, 101, 102, 103]), vec![101, 103]);

        // migration requires Resource.Migrate rather than Resource.Manage
        acl.insert_user_role("/resource/remote/guest/104", &user, "Administrator", true);
        let migrate_lacking = guests_lacking_privilege(
            "remote",
            &[100, 101, 102, 103, 104],
            PRIV_RESOURCE_MIGRATE,
            |path| acl.lookup_privs(&user, path),
        );
        assert_eq!(migrate_lacking, vec![101, 103]);
        assert_eq!(
            guests_lacking_privilege("remote", &[100], PRIV_RESOURCE_MIGRATE, |_| {
                PRIV_RESOURCE_MANAGE
            }),
            vec![100]
        );
    }

    #[test]
    fn unknown_target_node_is_rejected() {
        let node = |name: &str| -> ClusterResource {
            serde_json::from_value(json!({
                "id": format!("node/{name}"),
                "type": "node",
                "node": name,
            }))
            .unwrap()
        };
        let resources = [node("n1"), node("n2"), guest(100, "n3")];

        ensure_target_node("remote", "n2", &resources).unwrap();
        let err = ensure_target_node("remote", "n3", &resources)
            .unwrap_err()
            .downcast::<HttpError>()
            .unwrap();
        assert_eq!(err.code, StatusCode::NOT_FOUND);
        assert_eq!(err.message, "no such node 'n3' on remote 'remote'");
    }

    #[test]
    fn optional_parameters_are_only_sent_when_set() {
        let vms = || vec![100, 101];

        let start = serde_json::to_value(start_params(vms(), None)).unwrap();
        assert_eq!(start, json!({ "vms": [100, 101] }));
        let shutdown = serde_json::to_value(shutdown_params(vms(), None, None, None)).unwrap();
        assert_eq!(shutdown, json!({ "vms": [100, 101], "force-stop": true }));
        let shutdown_no_force =
            serde_json::to_value(shutdown_params(vms(), Some(false), None, None)).unwrap();
        assert_eq!(
            shutdown_no_force,
            json!({ "vms": [100, 101], "force-stop": false })
        );
        let hibernate = serde_json::to_value(hibernate_params(vms(), None)).unwrap();
        assert_eq!(hibernate, json!({ "vms": [100, 101], "to-disk": true }));
        let migrate =
            serde_json::to_value(migrate_params(vms(), "n2".into(), None, None, None)).unwrap();
        assert_eq!(migrate, json!({ "vms": [100, 101], "target": "n2" }));

        let shutdown =
            serde_json::to_value(shutdown_params(vms(), Some(false), Some(60), Some(4))).unwrap();
        assert_eq!(
            shutdown,
            json!({ "vms": [100, 101], "force-stop": false, "timeout": 60, "max-workers": 4 })
        );
        let shutdown_force =
            serde_json::to_value(shutdown_params(vms(), Some(true), None, None)).unwrap();
        assert_eq!(
            shutdown_force,
            json!({ "vms": [100, 101], "force-stop": true })
        );
        let migrate = serde_json::to_value(migrate_params(
            vms(),
            "n2".into(),
            Some(true),
            Some(true),
            Some(2),
        ))
        .unwrap();
        assert_eq!(
            migrate,
            json!({
                "vms": [100, 101],
                "target": "n2",
                "online": true,
                "with-local-disks": true,
                "max-workers": 2,
            })
        );
    }

    fn answer(status: u16, message: &str) -> proxmox_client::Error {
        let body = json!({ "data": null, "message": message, "status": status, "success": 0 });
        proxmox_client::HttpApiResponse {
            status: 200,
            content_type: Some("application/json;charset=UTF-8".into()),
            body: serde_json::to_vec(&body).unwrap(),
        }
        .expect_json::<PveUpid>()
        .err()
        .unwrap()
    }

    #[test]
    fn missing_cluster_action_returns_501_with_version_hint() {
        let missing = answer(
            501,
            "Method 'POST /cluster/bulk-action/guest/start' not implemented",
        );
        let err = map_bulk_result("remote", Err(missing))
            .err()
            .unwrap()
            .downcast::<HttpError>()
            .unwrap();
        assert_eq!(err.code, StatusCode::NOT_IMPLEMENTED);
        assert!(
            err.message.contains("pve-manager 9.0.13"),
            "{}",
            err.message
        );

        let upid = "UPID:n1:00039E4D:002638B8:67B4A9D1:bulk-start::root@pam:";
        let started = map_bulk_result("remote", Ok(upid.parse().unwrap())).unwrap();
        assert_eq!(started.to_string(), upid);

        for err in [
            answer(500, "Some error"),
            answer(403, "Permission check failed (/vms/100, VM.PowerMgmt)"),
            proxmox_client::Error::Client("timed out".into()),
        ] {
            let text = err.to_string();
            let mapped = map_bulk_result("remote", Err(err))
                .err()
                .map(|err| err.to_string());
            assert_eq!(mapped, Some(text));
        }
    }
}
