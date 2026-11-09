use anyhow::Error;
use http::{Method, StatusCode};
use proxmox_client::Error as ClientError;
use proxmox_section_config::typed::ApiSectionDataEntry;
use pve_api_types::{BulkStartGuests, ClusterResource, ClusterResourceKind, PveUpid};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use pdm_api_types::remotes::Remote;
use server::context::{PdmApplication, pdm_application};

pub mod common;

const FOLDER_ADMIN: &str = "acl:1:/folder/granted:manager@pdm:Administrator";
const FOLDER_OPERATOR: &str = "acl:1:/folder/granted:operator@pdm:ResourceOperator";
const SOURCE_GUEST: &str = "acl:0:/resource/site/guest/100:manager@pdm:Administrator";
const DESTINATION_GUEST: &str = "acl:0:/resource/dest/guest/200:manager@pdm:Administrator";

/// A change on the PDM side while the remote answers a discovery or opens a console proxy.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum DispatchRace {
    /// The API token of the remote changes.
    RotateToken,
    /// The remote moves to a folder without grants.
    Move,
    /// Only the grant on guest 100 of `site` remains.
    KeepSourceGuest,
    /// Only the grant on guest 200 of `dest` remains.
    KeepDestinationGuest,
    /// All grants are withdrawn.
    Revoke,
    /// All grants are withdrawn while the remote opens the console proxy.
    RevokeAtProxy,
}

fn file(app: &PdmApplication, folder: &str) -> Result<(), Error> {
    let raw = format!(
        "pve: site\n\tauthid manager@test!pdm\n\tnodes 10.0.0.1\n\ttoken -\n\tfolder {folder}\n"
    );
    app.remote_config()
        .write(Remote::parse_section_config("test", &raw)?)
}

common::test_pve_client!(DispatchClient {
    async fn cluster_resources(&self, _: Option<ClusterResourceKind>) -> Result<Vec<ClusterResource>, ClientError> {
        let count = self.state().get::<usize>("queries").unwrap_or(0);
        self.state().set("queries", &(count + 1));
        match self.state().get::<DispatchRace>("race") {
            Some(DispatchRace::RotateToken) => self.state().set("test-token", &"rotated"),
            Some(DispatchRace::Move) => file(&pdm_application(), "other").unwrap(),
            Some(DispatchRace::KeepSourceGuest) => common::set_acl(SOURCE_GUEST).unwrap(),
            Some(DispatchRace::KeepDestinationGuest) => common::set_acl(DESTINATION_GUEST).unwrap(),
            Some(DispatchRace::Revoke) => common::set_acl("").unwrap(),
            Some(DispatchRace::RevokeAtProxy) | None => (),
        }
        Ok([100, 101]
            .map(|vmid| {
                let guest = json!({
                    "id": format!("qemu/{vmid}"), "type": "qemu", "node": "pve", "vmid": vmid,
                });
                serde_json::from_value(guest).unwrap()
            })
            .into())
    }

    async fn qemu_firewall_options(&self, _: &str, _: u32) -> Result<pve_api_types::GuestFirewallOptions, ClientError> {
        self.state().set("forwarded", &true);
        Err(ClientError::Client("fake operation".into()))
    }

    async fn set_lxc_firewall_options(&self, _: &str, _: u32, _: pve_api_types::UpdateGuestFirewallOptions) -> Result<(), ClientError> {
        self.state().set("forwarded", &true);
        Err(ClientError::Client("fake operation".into()))
    }

    async fn qemu_vncproxy(&self, _: &str, _: u32, _: pve_api_types::QemuVncProxy) -> Result<pve_api_types::QemuVncTicket, ClientError> {
        self.state().set("forwarded", &true);
        if self.state().get::<DispatchRace>("race") == Some(DispatchRace::RevokeAtProxy) {
            common::set_acl("").unwrap();
        }
        Err(ClientError::Client("fake operation".into()))
    }

    async fn qemu_update_config(&self, _: &str, _: u32, _: pve_api_types::UpdateQemuConfig) -> Result<(), ClientError> {
        self.state().set("forwarded", &true);
        Err(ClientError::Client("fake operation".into()))
    }

    async fn lxc_update_config(&self, _: &str, _: u32, _: pve_api_types::UpdateLxcConfig) -> Result<(), ClientError> {
        self.state().set("forwarded", &true);
        Err(ClientError::Client("fake operation".into()))
    }

    async fn remote_migrate_qemu(&self, _: &str, _: u32, params: pve_api_types::RemoteMigrateQemu) -> Result<PveUpid, ClientError> {
        assert_eq!(params.target_vmid, Some(200));
        assert_eq!(params.delete, Some(true));
        self.state().set("forwarded", &true);
        Err(ClientError::Client("fake operation".into()))
    }

    async fn remote_migrate_lxc(&self, _: &str, _: u32, params: pve_api_types::RemoteMigrateLxc) -> Result<PveUpid, ClientError> {
        assert_eq!(params.target_vmid, Some(200));
        assert_eq!(params.delete, Some(true));
        self.state().set("forwarded", &true);
        Err(ClientError::Client("fake operation".into()))
    }

    async fn bulk_start_guests(&self, _: BulkStartGuests) -> Result<PveUpid, ClientError> {
        self.state().set("forwarded", &true);
        Err(ClientError::Client("fake operation".into()))
    }
});

/// The remote `site` filed in `granted`, next to the folder `other`, with `acl` as only entries.
/// The race, if any, happens when the remote answers.
fn setup(acl: &str, race: Option<DispatchRace>) -> Result<common::ExclusiveApp, Error> {
    let test = common::exclusive_app(|| {
        common::TestApplication::new().with_pve_remote("site", Default::default(), DispatchClient)
    });
    let app = &test.app;
    std::fs::write(
        app.product_config().config_dir().join("folders.cfg"),
        "folder: granted\n\nfolder: other\n",
    )?;
    file(app, "granted")?;
    common::set_acl(acl)?;
    if let Some(race) = race {
        test.factory.remote_state("site").set("race", &race);
    }
    Ok(test)
}

/// Call `method` on `path` below the PVE router as `user`.
async fn call_as(
    test: &common::ExclusiveApp,
    user: &str,
    method: Method,
    path: &[&str],
    params: Value,
) -> Result<Value, Error> {
    let env = &mut common::rpcenv_as(user, &test.app);
    common::call(&server::api::pve::ROUTER, method, path, params, env).await
}

/// The fake operations of the remote refuse every call, so their error proves that a call got
/// through.
fn assert_reached(result: Result<Value, Error>) {
    assert!(result.unwrap_err().to_string().contains("fake operation"));
}

/// The number of discoveries and whether the operation reached the remote.
fn outcome(test: &common::ExclusiveApp) -> (usize, bool) {
    let state = test.factory.remote_state("site");
    (
        state.get("queries").unwrap_or(0),
        state.get("forwarded").unwrap_or(false),
    )
}

async fn bulk_start(
    race: Option<DispatchRace>,
) -> Result<(Result<Value, Error>, usize, bool), Error> {
    let test = setup(FOLDER_OPERATOR, race)?;
    let path = ["remotes", "site", "bulk-action", "guest", "start"];
    let params = json!({"remote": "site", "vms": [100, 101]});
    let result = call_as(&test, "operator@pdm", Method::POST, &path, params).await;
    let (queries, forwarded) = outcome(&test);
    Ok((result, queries, forwarded))
}

#[tokio::test]
async fn bulk_start_refuses_guests_lost_during_discovery() -> Result<(), Error> {
    for race in [DispatchRace::Move, DispatchRace::Revoke] {
        let (result, queries, forwarded) = bulk_start(Some(race)).await?;
        common::assert_http_error!(result, StatusCode::FORBIDDEN);
        assert_eq!(queries, 1);
        assert!(!forwarded);
    }
    Ok(())
}

#[tokio::test]
async fn bulk_start_reaches_the_remote_after_one_discovery() -> Result<(), Error> {
    let (result, queries, forwarded) = bulk_start(None).await?;
    assert_reached(result);
    assert_eq!(queries, 1);
    assert!(forwarded);
    Ok(())
}

/// Call the firewall options of guest 100 for both guest types, each on a fresh setup, and check
/// the result, the number of discoveries and whether the call reached the remote.
async fn for_each_firewall_call(
    acl: &str,
    race: Option<DispatchRace>,
    node: Option<&str>,
    check: impl Fn(Result<Value, Error>, usize, bool),
) -> Result<(), Error> {
    for (guest, method) in [("qemu", Method::GET), ("lxc", Method::PUT)] {
        let test = setup(acl, race)?;
        let mut params = json!({"remote": "site", "vmid": 100});
        if let Some(node) = node {
            params["node"] = node.into();
        }
        let path = ["remotes", "site", guest, "100", "firewall", "options"];
        let result = call_as(&test, "manager@pdm", method, &path, params).await;
        let (queries, forwarded) = outcome(&test);
        check(result, queries, forwarded);
    }
    Ok(())
}

#[tokio::test]
async fn guest_calls_recheck_privileges_after_finding_the_node() -> Result<(), Error> {
    for race in [DispatchRace::Move, DispatchRace::Revoke] {
        for_each_firewall_call(
            FOLDER_ADMIN,
            Some(race),
            None,
            |result, queries, forwarded| {
                common::assert_http_error!(result, StatusCode::FORBIDDEN);
                assert_eq!(queries, 1);
                assert!(!forwarded);
            },
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn guest_calls_find_the_node_and_reach_the_remote() -> Result<(), Error> {
    for_each_firewall_call(FOLDER_ADMIN, None, None, |result, queries, forwarded| {
        assert_reached(result);
        assert_eq!(queries, 1);
        assert!(forwarded);
    })
    .await
}

#[tokio::test]
async fn guest_calls_with_a_node_check_once_without_discovery() -> Result<(), Error> {
    for_each_firewall_call("", None, Some("pve"), |result, queries, forwarded| {
        common::assert_http_error!(result, StatusCode::FORBIDDEN);
        assert_eq!(queries, 0);
        assert!(!forwarded);
    })
    .await?;
    for_each_firewall_call(
        FOLDER_ADMIN,
        None,
        Some("pve"),
        |result, queries, forwarded| {
            assert_reached(result);
            assert_eq!(queries, 0);
            assert!(forwarded);
        },
    )
    .await
}

/// Open a VNC proxy to guest 100 as the manager with `role` on the folder `granted`, and return
/// the result and whether the proxy call reached the remote.
async fn open_console(
    role: &str,
    race: Option<DispatchRace>,
) -> Result<(Result<Value, Error>, bool), Error> {
    let test = setup(&format!("acl:1:/folder/granted:manager@pdm:{role}"), race)?;
    test.factory
        .remote_state("site")
        .set("test-token", &"original");
    let path = ["remotes", "site", "qemu", "100", "vncproxy"];
    let params = json!({"remote": "site", "vmid": 100});
    let result = call_as(&test, "manager@pdm", Method::POST, &path, params).await;
    Ok((result, outcome(&test).1))
}

#[tokio::test]
async fn console_needs_the_console_privilege() -> Result<(), Error> {
    let (result, forwarded) = open_console("ResourceOperator", None).await?;
    common::assert_http_error!(result, StatusCode::FORBIDDEN);
    assert!(!forwarded);
    Ok(())
}

#[tokio::test]
async fn console_refuses_a_remote_moved_during_setup() -> Result<(), Error> {
    let (result, forwarded) = open_console("Administrator", Some(DispatchRace::Move)).await?;
    common::assert_http_error!(result, StatusCode::FORBIDDEN);
    assert!(!forwarded);
    Ok(())
}

#[tokio::test]
async fn console_refuses_a_token_rotated_during_setup() -> Result<(), Error> {
    let race = Some(DispatchRace::RotateToken);
    let (result, forwarded) = open_console("Administrator", race).await?;
    common::assert_http_error!(result, StatusCode::CONFLICT);
    assert!(!forwarded);
    Ok(())
}

#[tokio::test]
async fn console_rechecks_after_the_proxy_call() -> Result<(), Error> {
    let race = Some(DispatchRace::RevokeAtProxy);
    let (result, forwarded) = open_console("Administrator", race).await?;
    common::assert_http_error!(result, StatusCode::FORBIDDEN);
    assert!(forwarded);
    Ok(())
}

#[tokio::test]
async fn console_reaches_the_remote_with_the_console_privilege() -> Result<(), Error> {
    let (result, forwarded) = open_console("Administrator", None).await?;
    assert_reached(result);
    assert!(forwarded);
    Ok(())
}

/// Delete `prop` from the configuration of guest 100 while the remote-level grants go away
/// during discovery and the guest grant stays.
async fn edit_config(guest: &str, prop: &str) -> Result<(Result<Value, Error>, bool), Error> {
    let test = setup(FOLDER_ADMIN, Some(DispatchRace::KeepSourceGuest))?;
    let path = ["remotes", "site", guest, "100", "config"];
    let params = json!({"remote": "site", "vmid": 100, "delete": [prop]});
    let result = call_as(&test, "manager@pdm", Method::PUT, &path, params).await;
    Ok((result, outcome(&test).1))
}

#[tokio::test]
async fn config_edits_recheck_remote_privileges_after_discovery() -> Result<(), Error> {
    for (guest, prop) in [("qemu", "startup"), ("qemu", "tags"), ("lxc", "tags")] {
        let (result, forwarded) = edit_config(guest, prop).await?;
        common::assert_http_error!(result, StatusCode::FORBIDDEN);
        assert!(!forwarded, "{guest} {prop}");
    }
    Ok(())
}

#[tokio::test]
async fn container_startup_needs_only_the_guest_privilege() -> Result<(), Error> {
    let (result, forwarded) = edit_config("lxc", "startup").await?;
    assert_reached(result);
    assert!(forwarded);
    Ok(())
}

/// Migrate guest 100 of `site` to guest 200 of `dest` for both guest types, each on a fresh
/// setup, and check the result and whether the migration reached the source remote.
async fn for_each_migration(
    race: Option<DispatchRace>,
    check: impl Fn(Result<Value, Error>, bool),
) -> Result<(), Error> {
    let raw = "pve: site\n\tauthid manager@test!pdm\n\tnodes 10.0.0.1\n\ttoken -\n\n\
        pve: dest\n\tauthid manager@test!pdm\n\tnodes 10.0.0.2\n\ttoken -\n";
    for guest in ["qemu", "lxc"] {
        let test = setup(&format!("{SOURCE_GUEST}\n{DESTINATION_GUEST}"), race)?;
        test.app
            .remote_config()
            .write(Remote::parse_section_config("test", raw)?)?;
        let params = json!({
            "remote": "site",
            "vmid": 100,
            "target": "dest",
            "target-vmid": 200,
            "delete": true,
            "target-endpoint": "10.0.0.2",
            "target-storage": [],
            "target-bridge": [],
        });
        let path = ["remotes", "site", guest, "100", "remote-migrate"];
        let result = call_as(&test, "manager@pdm", Method::POST, &path, params).await;
        check(result, outcome(&test).1);
    }
    Ok(())
}

#[tokio::test]
async fn migration_rechecks_the_destination_guest() -> Result<(), Error> {
    for_each_migration(Some(DispatchRace::KeepSourceGuest), |result, forwarded| {
        common::assert_http_error!(result, StatusCode::FORBIDDEN);
        assert!(!forwarded);
    })
    .await
}

#[tokio::test]
async fn migration_rechecks_the_source_guest() -> Result<(), Error> {
    for_each_migration(
        Some(DispatchRace::KeepDestinationGuest),
        |result, forwarded| {
            common::assert_http_error!(result, StatusCode::FORBIDDEN);
            assert!(!forwarded);
        },
    )
    .await
}

#[tokio::test]
async fn migration_reaches_the_source_with_both_guests_granted() -> Result<(), Error> {
    for_each_migration(None, |result, forwarded| {
        assert_reached(result);
        assert!(forwarded);
    })
    .await
}
