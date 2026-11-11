use std::sync::Arc;

use pdm_api_types::resource::{AsResourceView, TopEntities};
use proxmox_router::cli::CliEnvironment;
use proxmox_router::{ApiHandler, RpcEnvironment};
use proxmox_rrd::rrd::DataSourceType;
use pve_api_types::{ClusterResource, ClusterResourceKind};
use serde_json::json;
use server::api::resources;
use server::metric_collection::rrd_cache::{self, RrdCache};

pub mod common;

common::test_pve_client!(InventoryClient {
    async fn cluster_resources(&self, _: Option<ClusterResourceKind>) -> Result<Vec<ClusterResource>, proxmox_client::Error> {
        Ok((100..=110).map(|vmid| serde_json::from_value(json!({
            "id": format!("qemu/{vmid}"), "type": "qemu", "vmid": vmid, "node": "r-node-0", "status": "running",
        })).unwrap()).collect())
    }

    async fn get_task_list(
        &self, node: &str, params: pve_api_types::ListTasks,
    ) -> Result<Vec<pve_api_types::ListTasksResponse>, proxmox_client::Error> {
        Ok((0..51).skip(params.start.unwrap_or(0) as usize)
            .take(params.limit.unwrap_or(50) as usize).map(|i| {
                let vmid = if i == 0 { 110 } else { 102 };
                serde_json::from_value(json!({
                    "upid": format!("UPID:{node}:0012ABCD:0A1B2C3D:{:08X}:qmstart:{vmid}:root@pam:", 1000 + i),
                    "node": node, "type": "qmstart", "id": vmid.to_string(), "pid": 0x12abcd,
                    "pstart": 0x0a1b2c3d, "starttime": 1000 + i, "user": "root@pam",
                })).unwrap()
            }).collect())
    }
});

#[tokio::test]
async fn inventory_search_counts_and_rankings_use_the_guest_acl() {
    common::test_setup();
    let acl = proxmox_access_control::acl::AclTree::from_raw(
        "acl:1:/resource/r:all@pdm,limited@pdm,nonode@pdm:Auditor\n\
         acl:1:/resource/r/node/r-node-0:nonode@pdm:NoAccess\n\
         acl:1:/resource/r/guest/110:limited@pdm:NoAccess\n\
         acl:0:/resource/r/guest/102:one@pdm:Auditor",
    )
    .unwrap();
    proxmox_access_control::acl::save_config(&acl).unwrap();
    let factory =
        common::TestApplication::new().with_pve_remote("r", Default::default(), InventoryClient);
    let app = server::context::init_with_factory(&factory).unwrap();
    let rrd = Arc::new(
        RrdCache::new(
            app.product_config().cache_dir(),
            Default::default(),
            Default::default(),
        )
        .unwrap(),
    );
    let now = proxmox_time::epoch_i64();
    for vmid in 100..=110 {
        rrd.update_value(
            &format!("pve/r/qemu/{vmid}/cpu_current"),
            vmid as f64,
            now - 120,
            DataSourceType::Gauge,
        );
    }
    rrd_cache::set_cache(rrd).unwrap();

    for (user, visible) in [
        ("root@pam", (100..=110).collect::<Vec<_>>()),
        ("all@pdm", (100..=110).collect()),
        ("limited@pdm", (100..110).collect()),
        ("one@pdm", vec![102]),
    ] {
        let mut env = CliEnvironment::new();
        let mut registry = proxmox_router::SharedStateRegistry::default();
        registry.register(app.clone()).unwrap();
        env.set_shared_state_registry(registry);
        env.set_auth_id(Some(user.into()));
        let list = resources::get_resources(3600, None, None, None, None, &mut env, app.clone())
            .await
            .unwrap();
        let ids: Vec<_> = list[0]
            .resources
            .iter()
            .map(|r| r.as_resource_view().vmid().unwrap())
            .collect();
        assert_eq!(ids, visible, "{user}");
        let search = resources::get_resources(
            3600,
            None,
            Some("id:110".into()),
            None,
            None,
            &mut env,
            app.clone(),
        )
        .await
        .unwrap();
        assert_eq!(!search.is_empty(), visible.contains(&110), "{user}");
        let status = resources::get_status(3600, None, None, &mut env, app.clone())
            .await
            .unwrap();
        assert_eq!(status.qemu.running as usize, visible.len(), "{user}");

        let method = resources::ROUTER
            .find_method(
                &["top-entities"],
                http::Method::GET,
                &mut Default::default(),
            )
            .unwrap();
        let ApiHandler::Sync(handler) = method.handler else {
            panic!("expected synchronous top entities handler")
        };
        let top: TopEntities = serde_json::from_value(
            handler(json!({"leaderboard-type": ["guest-cpu"]}), method, &mut env).unwrap(),
        )
        .unwrap();
        let ranked: Vec<_> = top
            .guest_cpu
            .iter()
            .map(|e| e.resource.as_resource_view().vmid().unwrap())
            .collect();
        assert_eq!(
            ranked,
            visible[visible.len().saturating_sub(10)..],
            "{user}"
        );
    }

    let mut registry = proxmox_router::SharedStateRegistry::default();
    registry.register(app).unwrap();
    let mut env = CliEnvironment::new();
    env.set_shared_state_registry(registry);
    let router = &server::api::pve::ROUTER;
    let get = |path: &[&str]| {
        router
            .find_method(path, http::Method::GET, &mut Default::default())
            .unwrap()
    };
    let method = get(&["firewall", "status"]);
    let ApiHandler::Async(handler) = method.handler else {
        panic!("expected async firewall status")
    };
    env.set_auth_id(Some("limited@pdm".into()));
    let status = handler(json!({}), method, &mut env).await.unwrap();
    let guests = status[0]["nodes"][0]["guests"].as_array().unwrap();
    assert_eq!(guests.len(), 10);
    assert!(guests.iter().all(|g| g["vmid"] != 110));
    let tasks_method = get(&["remotes", "r", "tasks"]);
    let ApiHandler::Async(list_tasks) = tasks_method.handler else {
        panic!("expected async task list")
    };
    for params in [
        json!({"remote": "r"}),
        json!({"remote": "r", "node": "r-node-0"}),
    ] {
        let tasks = list_tasks(params, tasks_method, &mut env).await.unwrap();
        let tasks = tasks.as_array().unwrap();
        assert_eq!(tasks.len(), 50);
        assert!(tasks.iter().all(|task| task["id"] == "102"));
        assert_eq!(tasks[49]["starttime"], 1050);
    }
    env.set_auth_id(Some("nonode@pdm".into()));
    let status = handler(json!({}), method, &mut env).await.unwrap();
    assert_eq!(status[0]["nodes"], json!([]));
    let method = get(&["remotes", "r", "nodes", "r-node-0", "firewall", "status"]);
    let ApiHandler::Async(handler) = method.handler else {
        panic!("expected async node firewall status")
    };
    common::assert_http_error!(
        handler(json!({"remote":"r","node":"r-node-0"}), method, &mut env).await,
        http::StatusCode::FORBIDDEN
    );
}
