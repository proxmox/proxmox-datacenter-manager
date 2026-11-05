use anyhow::Error;
use pdm_api_types::remotes::{Remote, RemoteUpdater};
use proxmox_section_config::typed::ApiSectionDataEntry;
use server::api::remotes::update_remote;

pub mod common;

#[tokio::test]
async fn update_respects_per_remote_lock() -> Result<(), Error> {
    common::test_setup();
    let app = server::context::init_with_factory(&common::TestApplication::new())?;
    let config = app.remote_config();
    let entry = "\tauthid admin@test!token\n\tnodes 10.0.0.1\n\ttoken secret\n";
    config.write(Remote::parse_section_config(
        "remotes.cfg",
        &format!("pve: pve-prod\n{entry}\npve: pve-staging\n{entry}"),
    )?)?;

    let update = |id: &str| {
        update_remote(
            id.into(),
            RemoteUpdater {
                token: Some("updated".into()),
                ..Default::default()
            },
            None,
            None,
            None,
            &mut common::rpcenv(),
            app.clone(),
        )
    };
    let token = |id: &str| config.read().unwrap().0.get(id).unwrap().token.clone();
    let lock = config.lock_remote("pve-prod")?;
    update("pve-staging")?;
    assert_eq!(token("pve-staging"), "updated");
    assert!(update("pve-prod").is_err());
    assert_eq!(token("pve-prod"), "secret");
    drop(lock);
    update("pve-prod")?;
    assert_eq!(token("pve-prod"), "updated");
    Ok(())
}
