use std::sync::Once;

use http::{Method, StatusCode};
use proxmox_access_control::{CachedUserInfo, acl};
use proxmox_client::Error as ClientError;
use proxmox_router::cli::CliEnvironment;
use proxmox_router::{ApiHandler, RpcEnvironment, check_api_permission};
use pve_api_types::{
    BulkShutdownGuests, BulkStartGuests, ClusterResource, ClusterResourceKind, PveUpid,
};
use serde_json::json;

pub mod common;

fn setup_acl() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        common::test_setup();
        let acl = acl::AclTree::from_raw(
            "acl:1:/resource/r:operator@pdm:ResourceOperator\n\
             acl:1:/resource/r/guest/101:operator@pdm:NoAccess\n\
             acl:1:/resource/r:reader@pdm:ResourceAuditor\n\
             acl:1:/resource/r:admin@pdm:Administrator\n\
             acl:1:/resource/r:audit@pdm:Auditor",
        )
        .unwrap();
        acl::save_config(&acl).unwrap();
    });
}

#[tokio::test]
async fn single_guest_power_does_not_grant_management_or_console() {
    setup_acl();
    let info = CachedUserInfo::new().unwrap();
    for guest in ["qemu", "lxc"] {
        let allowed = |action, vmid, user| {
            let mut params = Default::default();
            let method = server::api::pve::ROUTER
                .find_method(
                    &["remotes", "r", guest, vmid, action],
                    Method::POST,
                    &mut params,
                )
                .unwrap();
            check_api_permission(method.access.permission, Some(user), &params, &info)
        };
        let basic = ["start", "shutdown", "reboot", "stop"];
        let restricted = ["snapshot", "migrate", "termproxy"];
        for action in basic.into_iter().chain(restricted).chain(
            ["reset", "suspend", "resume", "vncproxy"]
                .into_iter()
                .filter(|_| guest == "qemu"),
        ) {
            assert_eq!(
                allowed(action, "100", "operator@pdm"),
                basic.contains(&action),
                "{guest}/{action}"
            );
            assert!(!allowed(action, "101", "operator@pdm"));
            assert!(!allowed(action, "100", "reader@pdm"));
            assert!(!allowed(action, "100", "audit@pdm"));
            assert!(allowed(action, "100", "admin@pdm"));
        }
    }
}

common::test_pve_client!(PowerClient {
    async fn cluster_resources(&self, _: Option<ClusterResourceKind>) -> Result<Vec<ClusterResource>, ClientError> {
        self.state().set("discovery", &true);
        Ok(vec![serde_json::from_value(json!({"id":"qemu/100", "type":"qemu", "vmid":100})).unwrap()])
    }

    async fn bulk_start_guests(&self, _: BulkStartGuests) -> Result<PveUpid, ClientError> {
        Err(ClientError::Api(StatusCode::FORBIDDEN, "remote refused start".into()))
    }

    async fn bulk_shutdown_guests(&self, _: BulkShutdownGuests) -> Result<PveUpid, ClientError> {
        Err(ClientError::Api(StatusCode::FORBIDDEN, "remote refused shutdown".into()))
    }
});

#[tokio::test]
async fn bulk_power_requires_each_guest_and_keeps_remote_refusals() {
    setup_acl();
    let state = common::TestRemoteState::default();
    let factory = common::TestApplication::new().with_pve_remote("r", state.clone(), PowerClient);
    let _app = server::context::init_with_factory(&factory).unwrap();
    let mut env = CliEnvironment::new();
    env.set_auth_id(Some("operator@pdm".into()));
    for action in ["start", "shutdown", "migrate", "hibernate"] {
        let method = server::api::pve::ROUTER
            .find_method(
                &["remotes", "r", "bulk-action", "guest", action],
                Method::POST,
                &mut Default::default(),
            )
            .unwrap();
        let ApiHandler::Async(call) = method.handler else {
            panic!("expected async handler")
        };
        for vms in [vec![100], vec![100, 101]] {
            let permitted = vms.len() == 1 && matches!(action, "start" | "shutdown");
            state.set("discovery", &false);
            let mut params = json!({"remote": "r", "vms": vms});
            if action == "migrate" {
                params["target"] = "node2".into();
            }
            let err = call(params, method, &mut env).await.unwrap_err();
            assert_eq!(state.get("discovery"), Some(permitted), "{action}: {vms:?}");
            if permitted {
                assert!(
                    matches!(err.downcast_ref::<ClientError>(), Some(ClientError::Api(StatusCode::FORBIDDEN, msg)) if msg == &format!("remote refused {action}"))
                );
            } else {
                assert_eq!(
                    err.downcast_ref::<proxmox_router::HttpError>()
                        .unwrap()
                        .code,
                    StatusCode::FORBIDDEN
                );
            }
        }
    }
}
