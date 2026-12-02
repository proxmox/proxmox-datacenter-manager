use proxmox_router::{RpcEnvironment, cli::CliEnvironment};
use pve_api_types::{ListZonesType, SdnVnet, SdnVnetType, SdnZone};

use crate::common::{ExclusiveApp, TestApplication, rpcenv};

pub mod common;

common::test_pve_client!(SdnPveClient {
    async fn list_zones(
        &self,
        _pending: Option<bool>,
        _running: Option<bool>,
        _ty: Option<ListZonesType>,
    ) -> Result<Vec<SdnZone>, proxmox_client::Error> {
        common::read_captured_response(&format!(
            "tests/api_responses/pve/{}/list_zones.json",
            self.remote(),
        )).await
    }

    async fn list_vnets(
        &self,
        _pending: Option<bool>,
        _running: Option<bool>,
    ) -> Result<Vec<SdnVnet>, proxmox_client::Error> {
        common::read_captured_response(&format!(
            "tests/api_responses/pve/{}/list_vnets.json",
            self.remote(),
        )).await
    }
});

fn setup() -> ExclusiveApp {
    common::exclusive_app(|| {
        TestApplication::new()
            .with_pve_remote("remote-a", Default::default(), SdnPveClient)
            .with_pve_remote("remote-b", Default::default(), SdnPveClient)
    })
}

#[tokio::test]
async fn test_lists_zones() {
    let test = setup();

    let mut result = server::api::sdn::zones::list_zones(
        None,
        None,
        None,
        None,
        &mut rpcenv(),
        test.app.clone(),
    )
    .await
    .unwrap();

    // We don't guarantee any ordering
    result.sort_by(|a, b| a.remote.cmp(&b.remote));

    assert_eq!(result.len(), 2);

    assert_eq!(result[0].remote, "remote-a");
    assert_eq!(result[0].zone.zone, "aaaa");
    assert_eq!(result[0].zone.ty, ListZonesType::Simple);
    assert_eq!(result[1].remote, "remote-b");
    assert_eq!(result[1].zone.zone, "bbbb");
    assert_eq!(result[1].zone.ty, ListZonesType::Simple);
}

#[tokio::test]
async fn sdn_lists_require_audit_on_the_selected_remote() {
    let test = setup();
    common::set_acl(
        "acl:0:/resource/remote-a/guest/100:guest@pdm:Auditor\n\
         acl:0:/resource/remote-a:reader@pdm:Auditor",
    )
    .unwrap();
    let app = &test.app;
    let mut env = CliEnvironment::new();
    env.set_auth_id(Some("none@pdm".into()));
    common::assert_http_error!(
        server::api::sdn::vnets::list_vnets(None, None, None, &mut env, app.clone()).await,
        http::StatusCode::FORBIDDEN
    );
    for (user, name, expected) in [
        ("guest@pdm", None, None),
        ("reader@pdm", None, Some("remote-a")),
        ("reader@pdm", Some("remote-b"), None),
        ("root@pam", Some("remote-b"), Some("remote-b")),
    ] {
        env.set_auth_id(Some(user.into()));
        let names = name.map(|n| [String::from(n)].into());
        let rows = server::api::sdn::vnets::list_vnets(None, None, names, &mut env, app.clone())
            .await
            .unwrap();
        assert!(rows.iter().map(|r| r.remote.as_str()).eq(expected));
    }
}

#[tokio::test]
async fn test_lists_vnets() {
    let test = setup();

    let mut result =
        server::api::sdn::vnets::list_vnets(None, None, None, &mut rpcenv(), test.app.clone())
            .await
            .unwrap();

    // We don't guarantee any ordering
    result.sort_by(|a, b| a.remote.cmp(&b.remote));

    assert_eq!(result.len(), 2);

    assert_eq!(result[0].remote, "remote-a");
    assert_eq!(result[0].vnet.vnet, "aaaavnet");
    assert_eq!(result[0].vnet.ty, SdnVnetType::Vnet);
    assert_eq!(result[1].remote, "remote-b");
    assert_eq!(result[1].vnet.vnet, "bbbbvnet");
    assert_eq!(result[1].vnet.ty, SdnVnetType::Vnet);
}
