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

const FOLDER_OPERATOR: &str = "acl:1:/folder/granted:operator@pdm:ResourceOperator";

/// A change on the PDM side while the remote answers a discovery.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum DispatchRace {
    /// The remote moves to a folder without grants.
    Move,
    /// All grants are withdrawn.
    Revoke,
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
            Some(DispatchRace::Move) => file(&pdm_application(), "other").unwrap(),
            Some(DispatchRace::Revoke) => common::set_acl("").unwrap(),
            None => (),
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
