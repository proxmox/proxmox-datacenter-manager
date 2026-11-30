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
            "id": format!("qemu/{vmid}"), "type": "qemu", "vmid": vmid, "status": "running",
        })).unwrap()).collect())
    }
});

#[tokio::test]
async fn inventory_search_counts_and_rankings_use_the_guest_acl() {
    common::test_setup();
    let acl = proxmox_access_control::acl::AclTree::from_raw(
        "acl:1:/resource/r:all@pdm,limited@pdm:Auditor\n\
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
        env.set_auth_id(Some(user.into()));
        let list = resources::get_resources(3600, None, None, None, &mut env)
            .await
            .unwrap();
        let ids: Vec<_> = list[0]
            .resources
            .iter()
            .map(|r| r.as_resource_view().vmid().unwrap())
            .collect();
        assert_eq!(ids, visible, "{user}");
        let search = resources::get_resources(3600, None, Some("id:110".into()), None, &mut env)
            .await
            .unwrap();
        assert_eq!(!search.is_empty(), visible.contains(&110), "{user}");
        let status = resources::get_status(3600, None, &mut env).await.unwrap();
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
}
