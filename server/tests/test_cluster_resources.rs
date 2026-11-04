use anyhow::Error;
use http::{Method, StatusCode};
use proxmox_section_config::typed::ApiSectionDataEntry;
use pve_api_types::{ClusterResource, ClusterResourceKind};
use serde_json::{Value, json};

use pdm_api_types::remotes::Remote;
use server::acl::PlacementPermissions;
use server::context::PdmApplication;

pub mod common;

common::test_pve_client!(ClusterClient {
    async fn cluster_resources(&self, _: Option<ClusterResourceKind>) -> Result<Vec<ClusterResource>, proxmox_client::Error> {
        self.state().set("queried", &true);
        if self.state().get("fail") == Some(true) {
            return Err(proxmox_client::Error::Client("endpoint details".into()));
        }
        Ok([100, 101].map(|vmid| serde_json::from_value(json!({
            "id": format!("qemu/{vmid}"), "type": "qemu", "vmid": vmid, "node": "pve1",
        })).unwrap()).into())
    }
});

/// `guest@pdm` audits guest 100 of the remote `site`, `remote@pdm` the whole remote.
fn setup() -> Result<common::ExclusiveApp, Error> {
    let test = common::exclusive_app(|| {
        common::TestApplication::new().with_pve_remote("site", Default::default(), ClusterClient)
    });
    common::set_acl(
        "acl:0:/resource/site/guest/100:guest@pdm:ResourceAuditor\n\
         acl:1:/resource/site:remote@pdm:ResourceAuditor",
    )?;
    Ok(test)
}

async fn list(app: &PdmApplication, user: &str) -> Result<Value, Error> {
    common::call(
        &server::api::pve::ROUTER,
        Method::GET,
        &["remotes", "site", "resources"],
        json!({}),
        &mut common::rpcenv_as(user, app),
    )
    .await
}

/// Write a new revision of the remote configuration, which the next request reads instead of the
/// cached placement.
fn new_revision(app: &PdmApplication) -> Result<(), Error> {
    app.remote_config().write(Remote::parse_section_config(
        "remotes.cfg",
        "pve: site\n\tauthid root@pam!pdm\n\tnodes 192.0.2.1\n\ttoken -\n",
    )?)
}

#[tokio::test]
async fn child_audit_lists_its_rows_from_one_config_read() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let state = test.factory.remote_state("site");
    let info = PlacementPermissions::new(app)?;
    for (user, count) in [("none@pdm", 0), ("guest@pdm", 1), ("remote@pdm", 2)] {
        assert!(common::admits(
            &server::api::pve::ROUTER,
            Method::GET,
            &["remotes", "site", "resources"],
            user,
            &info
        ));
        state.set("queried", &false);
        new_revision(app)?;
        let reads = test.factory.remote_config_reads();
        let result = list(app, user).await;
        assert_eq!(test.factory.remote_config_reads() - reads, 1, "{user}");
        assert_eq!(state.get("queried"), Some(count != 0));
        if count == 0 {
            common::assert_http_error!(result, StatusCode::FORBIDDEN);
        } else {
            let rows = result?;
            assert_eq!(rows.as_array().unwrap().len(), count);
            assert_eq!(rows[0]["vmid"], 100);
        }
    }
    Ok(())
}

#[tokio::test]
async fn unchanged_configuration_is_read_from_the_placement_cache() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    new_revision(app)?;
    let rows = list(app, "remote@pdm").await?;
    let reads = test.factory.remote_config_reads();
    assert_eq!(list(app, "remote@pdm").await?, rows);
    assert_eq!(test.factory.remote_config_reads(), reads);
    Ok(())
}

#[tokio::test]
async fn remote_errors_reach_remote_auditors_only() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    test.factory.remote_state("site").set("fail", &true);
    for (user, sees_details) in [("guest@pdm", false), ("remote@pdm", true)] {
        let err = list(app, user).await.unwrap_err();
        assert_eq!(err.to_string().contains("endpoint details"), sees_details);
    }
    Ok(())
}

#[tokio::test]
async fn node_list_rechecks_audit_after_router_admission() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let info = PlacementPermissions::new(app)?;
    assert!(common::admits(
        &server::api::pve::ROUTER,
        Method::GET,
        &["remotes", "site", "nodes"],
        "remote@pdm",
        &info
    ));
    common::set_acl("acl:0:/resource/site/node/site-node-0:remote@pdm:ResourceAuditor")?;
    common::assert_http_error!(
        server::api::pve::list_nodes(
            "site".into(),
            &mut common::rpcenv_as("remote@pdm", app),
            app.clone()
        )
        .await,
        StatusCode::FORBIDDEN
    );
    Ok(())
}
