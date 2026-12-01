use anyhow::Error;
use http::StatusCode;
use pdm_api_types::ConfigDigest;
use pdm_api_types::remotes::{DeletableRemoteProperty, Remote, RemoteUpdater};
use pdm_config::folders;
use proxmox_router::RpcEnvironment;
use proxmox_section_config::typed::ApiSectionDataEntry;
use serde::{Deserialize, Serialize};
use server::api::remotes::{add_remote, list_remotes, remote_config, remove_remote, update_remote};
use server::context::{PdmApplication, pdm_application};

pub mod common;

const MANAGER: &str = "manager@pdm";
const RESOURCE_ADMIN: &str =
    "acl:0:/resource:manager@pdm:Administrator\nacl:0:/resource/onboard:manager@pdm:Administrator";

/// Grant the manager resource administration, and with `placement` also the access
/// administration that filing remotes into folders needs.
fn set_admin(placement: bool) {
    let mut raw = RESOURCE_ADMIN.to_string();
    if placement {
        raw.push_str("\nacl:0:/access/acl:manager@pdm:Administrator");
    }
    common::set_acl(&raw).unwrap();
}

/// A change on the PDM side while the remote creates the onboarding token.
#[derive(Clone, Copy, Serialize, Deserialize)]
enum TokenCreationRace {
    DeleteHome,
    RevokeAccess,
}

common::test_pve_client!(OnboardingClient {
    async fn create_token(&self, user: &str, name: &str, _: pve_api_types::CreateToken) -> Result<pve_api_types::CreateTokenResponse, proxmox_client::Error> {
        self.state().set("created", &true);
        let app = pdm_application();
        let _lock = folders::lock_config(app.product_config()).unwrap();
        match self.state().get::<TokenCreationRace>("race") {
            Some(TokenCreationRace::DeleteHome) => std::fs::remove_file(app.product_config().config_dir().join(folders::FILENAME)).unwrap(),
            Some(TokenCreationRace::RevokeAccess) => set_admin(false),
            None => (),
        }
        Ok(serde_json::from_value(serde_json::json!({"full-tokenid": format!("{user}!{name}"), "info": {}, "value": "secret"})).unwrap())
    }

    async fn delete_token(&self, user: &str, name: &str) -> Result<(), proxmox_client::Error> {
        self.state().set("deleted", &format!("{user}!{name}"));
        Ok(())
    }
});

/// The `hidden` folder, without remotes.
fn setup() -> Result<common::ExclusiveApp, Error> {
    let test = common::exclusive_app(|| {
        common::TestApplication::new().with_pve_remote(
            "onboard",
            Default::default(),
            OnboardingClient,
        )
    });
    let app = &test.app;
    app.remote_config().write(Default::default())?;
    std::fs::write(
        app.product_config().config_dir().join(folders::FILENAME),
        "folder: hidden\n",
    )?;
    Ok(test)
}

/// The remote `onboard` as onboarding files it into `hidden`.
fn filed_remote(app: &PdmApplication) -> Result<(), Error> {
    app.remote_config().write(Remote::parse_section_config(
        "test",
        "pve: onboard\n\tauthid admin@test!pdm\n\tnodes 10.0.0.1\n\ttoken secret\n\tfolder hidden\n\tdisable 1\n",
    )?)?;
    Ok(())
}

fn home(app: &PdmApplication) -> Result<Option<String>, Error> {
    Ok(app.remote_config().read()?.0["onboard"].folder.clone())
}

fn move_to(folder: &str) -> RemoteUpdater {
    RemoteUpdater {
        folder: Some(folder.into()),
        ..Default::default()
    }
}

fn entry() -> Remote {
    Remote::parse_section_config("test", "pve: onboard\n\tauthid admin@test\n\tnodes 10.0.0.1\n\ttoken password\n\tfolder hidden\n\tdisable 1\n").unwrap().remove("onboard").unwrap()
}

async fn onboard(app: &PdmApplication) -> Result<(), Error> {
    add_remote(
        entry(),
        Some("pdm".into()),
        &mut common::rpcenv_as(MANAGER, app),
        app.clone(),
    )
    .await
}

/// Onboarding refused by `race` deletes the token it created and adds no remote.
async fn check_race_rollback(race: TokenCreationRace, status: StatusCode) -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let state = test.factory.remote_state("onboard");
    set_admin(true);
    state.set("race", &race);
    common::assert_http_error!(onboard(app).await, status);
    assert_eq!(
        state.get::<String>("deleted").as_deref(),
        Some("admin@test!pdm")
    );
    assert!(!app.remote_config().read()?.0.contains_key("onboard"));
    Ok(())
}

#[tokio::test]
async fn filing_a_new_remote_needs_access_admin_before_token_creation() -> Result<(), Error> {
    let test = setup()?;
    set_admin(false);
    common::assert_http_error!(onboard(&test.app).await, StatusCode::FORBIDDEN);
    let state = test.factory.remote_state("onboard");
    assert_eq!(state.get::<bool>("created"), None);
    Ok(())
}

#[tokio::test]
async fn onboarding_deletes_its_token_when_the_home_vanishes() -> Result<(), Error> {
    check_race_rollback(TokenCreationRace::DeleteHome, StatusCode::NOT_FOUND).await
}

#[tokio::test]
async fn onboarding_deletes_its_token_when_access_is_revoked() -> Result<(), Error> {
    check_race_rollback(TokenCreationRace::RevokeAccess, StatusCode::FORBIDDEN).await
}

#[tokio::test]
async fn onboarded_remote_joins_its_folder() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    set_admin(true);
    onboard(app).await?;
    assert!(
        app.placement()?
            .members("hidden")?
            .unwrap()
            .contains("onboard")
    );
    let (_, digest) = app.remote_config().read()?;
    let mut env = common::rpcenv_as(MANAGER, app);
    let remote = remote_config("onboard".into(), &mut env, app.clone())?;
    assert_eq!(remote.folder.as_deref(), Some("hidden"));
    assert_eq!(env.result_attrib()["digest"], digest.to_hex());
    Ok(())
}

#[tokio::test]
async fn remote_reads_hide_the_token_and_placement_from_non_admins() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    filed_remote(app)?;
    set_admin(false);
    let env = &mut common::rpcenv_as(MANAGER, app);
    for remote in [
        list_remotes(None, env, app.clone())?.pop().unwrap().remote,
        remote_config("onboard".into(), env, app.clone())?,
    ] {
        assert!(remote.token.is_empty());
        assert!(
            !serde_json::to_value(remote)?
                .as_object()
                .unwrap()
                .contains_key("folder")
        );
    }
    Ok(())
}

#[tokio::test]
async fn non_admins_cannot_move_or_remove_a_filed_remote() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let state = test.factory.remote_state("onboard");
    filed_remote(app)?;
    set_admin(false);
    let (_, digest) = app.remote_config().read()?;
    let env = &mut common::rpcenv_as(MANAGER, app);
    common::assert_http_error!(
        update_remote(
            "onboard".into(),
            Default::default(),
            Some(vec![DeletableRemoteProperty::Folder]),
            Some(digest.clone()),
            None,
            env,
            app.clone()
        ),
        StatusCode::FORBIDDEN
    );
    common::assert_http_error!(
        update_remote(
            "onboard".into(),
            RemoteUpdater {
                folder: Some("missing".into()),
                ..Default::default()
            },
            None,
            None,
            None,
            env,
            app.clone()
        ),
        StatusCode::FORBIDDEN
    );
    state.set("deleted", &"");
    common::assert_http_error!(
        remove_remote("onboard".into(), true, env, app.clone()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(state.get::<String>("deleted").as_deref(), Some(""));
    assert_eq!(app.remote_config().read()?.1, digest);
    Ok(())
}

#[tokio::test]
async fn access_admins_can_unfile_a_remote() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    filed_remote(app)?;
    set_admin(true);
    let (_, digest) = app.remote_config().read()?;
    update_remote(
        "onboard".into(),
        Default::default(),
        Some(vec![DeletableRemoteProperty::Folder]),
        Some(digest),
        None,
        &mut common::rpcenv_as(MANAGER, app),
        app.clone(),
    )?;
    assert!(
        app.remote_config()
            .read()?
            .0
            .get("onboard")
            .unwrap()
            .folder
            .is_none()
    );
    assert!(app.placement()?.members("hidden")?.unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn access_admins_move_a_remote_into_a_nested_folder() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    std::fs::write(
        app.product_config().config_dir().join(folders::FILENAME),
        "folder: hidden\n\nfolder: hidden/test\n\nfolder: other\n\nfolder: other/test\n",
    )?;
    filed_remote(app)?;
    set_admin(true);
    let updater = || RemoteUpdater {
        folder: Some("other/test".into()),
        ..Default::default()
    };
    let env = &mut common::rpcenv_as(MANAGER, app);
    // a move reviewed before a grant on the destination changed is refused
    let (_, reviewed) = proxmox_access_control::acl::config()?;
    common::set_acl(&format!(
        "{RESOURCE_ADMIN}\nacl:0:/access/acl:{MANAGER}:Administrator\n\
         acl:1:/folder/other:auditor@pdm:ResourceAuditor"
    ))?;
    common::assert_http_error!(
        update_remote(
            "onboard".into(),
            updater(),
            None,
            None,
            Some(reviewed),
            env,
            app.clone()
        ),
        StatusCode::CONFLICT
    );
    let (_, reviewed) = proxmox_access_control::acl::config()?;
    update_remote(
        "onboard".into(),
        updater(),
        None,
        None,
        Some(reviewed),
        env,
        app.clone(),
    )?;
    let placement = app.placement()?;
    for (folder, filed) in [
        ("hidden", false),
        ("hidden/test", false),
        ("other", true),
        ("other/test", true),
    ] {
        assert_eq!(
            placement.members(folder)?.unwrap().contains("onboard"),
            filed,
            "{folder}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn keeping_a_remote_in_its_folder_needs_no_current_review() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    filed_remote(app)?;
    set_admin(true);
    let (_, reviewed) = proxmox_access_control::acl::config()?;
    common::set_acl(&format!(
        "{RESOURCE_ADMIN}\nacl:0:/access/acl:{MANAGER}:Administrator\n\
         acl:1:/folder/hidden:auditor@pdm:ResourceAuditor"
    ))?;
    update_remote(
        "onboard".into(),
        move_to("hidden"),
        None,
        None,
        Some(reviewed),
        &mut common::rpcenv_as(MANAGER, app),
        app.clone(),
    )?;
    assert_eq!(home(app)?.as_deref(), Some("hidden"));
    Ok(())
}

#[tokio::test]
async fn a_stale_remote_config_is_reported_before_the_move_checks() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    filed_remote(app)?;
    set_admin(false);
    common::assert_http_error!(
        update_remote(
            "onboard".into(),
            move_to("missing"),
            None,
            Some(ConfigDigest::from_slice("stale")),
            None,
            &mut common::rpcenv_as(MANAGER, app),
            app.clone(),
        ),
        StatusCode::CONFLICT,
        "remotes changed since the move was reviewed"
    );
    // non-move remote edits keep the generic modification check
    let err = update_remote(
        "onboard".into(),
        RemoteUpdater::default(),
        None,
        Some(ConfigDigest::from_slice("stale")),
        None,
        &mut common::rpcenv_as(MANAGER, app),
        app.clone(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("detected modified configuration"),
        "{err}"
    );
    Ok(())
}

#[tokio::test]
async fn a_new_folder_wins_over_clearing_the_folder() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    std::fs::write(
        app.product_config().config_dir().join(folders::FILENAME),
        "folder: hidden\n\nfolder: other\n",
    )?;
    filed_remote(app)?;
    set_admin(true);
    update_remote(
        "onboard".into(),
        move_to("other"),
        Some(vec![DeletableRemoteProperty::Folder]),
        None,
        None,
        &mut common::rpcenv_as(MANAGER, app),
        app.clone(),
    )?;
    assert_eq!(home(app)?.as_deref(), Some("other"));
    Ok(())
}

#[tokio::test]
async fn corrupt_remote_config_reports_service_unavailable() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    std::fs::write(
        app.product_config().config_dir().join("remotes.cfg"),
        "not a valid section config\n",
    )?;
    common::assert_http_error!(
        update_remote(
            "onboard".into(),
            move_to("hidden"),
            None,
            None,
            None,
            &mut common::rpcenv_as("root@pam", app),
            app.clone(),
        ),
        StatusCode::SERVICE_UNAVAILABLE,
        "remote configuration unavailable"
    );
    Ok(())
}
