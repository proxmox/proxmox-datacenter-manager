use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use anyhow::Error;
use http::StatusCode;
use pdm_api_types::{ConfigDigest, folders::Folder};
use proxmox_router::RpcEnvironment;
use server::api::config::folders::{self, notes};
use server::context::PdmApplication;

pub mod common;

const MARKDOWN: &str = "\"quoted\" heading\r\n\n```\n\tindented \\code\n```\n  ";

fn folder(path: &str) -> Folder {
    Folder {
        path: path.into(),
        comment: Some("short summary".into()),
    }
}

fn site() -> Folder {
    folder("site")
}

fn notes_path(app: &PdmApplication) -> PathBuf {
    app.product_config().config_dir().join("folder-site.md")
}

/// The folder `site` without notes.
fn setup() -> Result<common::ExclusiveApp, Error> {
    let test = common::exclusive_app(common::TestApplication::new);
    let app = &test.app;
    folders::add_folder(app.clone(), site(), None, &mut common::rpcenv())?;
    Ok(test)
}

/// [`MARKDOWN`] as notes of `site`, readable by `reader@pdm`. `admin@pdm` administers access but
/// has no access to the folder itself.
fn setup_with_notes() -> Result<common::ExclusiveApp, Error> {
    let test = setup()?;
    let app = &test.app;
    let empty = ConfigDigest::from_slice([]);
    notes::update_notes(
        app.clone(),
        "site".into(),
        MARKDOWN.into(),
        empty,
        &mut common::rpcenv(),
    )?;
    common::set_acl(
        "acl:0:/folder/site:reader@pdm:ResourceAuditor\n\
         acl:1:/access/acl:admin@pdm:Administrator\n\
         acl:0:/folder/site:admin@pdm:NoAccess",
    )?;
    Ok(test)
}

#[tokio::test]
async fn new_folder_starts_without_stale_notes() -> Result<(), Error> {
    let test = common::exclusive_app(common::TestApplication::new);
    let app = &test.app;
    let path = notes_path(app);
    let mut root = common::rpcenv();
    fs::write(&path, "stale notes")?;
    folders::add_folder(app.clone(), site(), None, &mut root)?;
    assert!(!path.exists());
    assert_eq!(notes::get_notes(app.clone(), "site".into(), &mut root)?, "");
    let empty = ConfigDigest::from_slice([]);
    assert_eq!(root.result_attrib()["digest"], empty.to_hex());
    Ok(())
}

#[tokio::test]
async fn notes_are_stored_byte_exact_and_private() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let path = notes_path(app);
    let empty = ConfigDigest::from_slice([]);
    notes::update_notes(
        app.clone(),
        "site".into(),
        MARKDOWN.into(),
        empty,
        &mut common::rpcenv(),
    )?;
    assert_eq!(fs::read(&path)?, MARKDOWN.as_bytes());
    assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o640);
    Ok(())
}

#[tokio::test]
async fn notes_update_refuses_a_stale_digest() -> Result<(), Error> {
    let test = setup_with_notes()?;
    let app = &test.app;
    let empty = ConfigDigest::from_slice([]);
    assert!(
        notes::update_notes(
            app.clone(),
            "site".into(),
            "lost".into(),
            empty,
            &mut common::rpcenv()
        )
        .is_err()
    );
    assert_eq!(fs::read(notes_path(app))?, MARKDOWN.as_bytes());
    Ok(())
}

#[tokio::test]
async fn folder_readers_get_notes_but_cannot_change_them() -> Result<(), Error> {
    let test = setup_with_notes()?;
    let app = &test.app;
    let mut env = common::rpcenv_as("reader@pdm", app);
    assert_eq!(
        notes::get_notes(app.clone(), "site".into(), &mut env)?,
        MARKDOWN
    );
    let digest = ConfigDigest::from_slice(MARKDOWN);
    assert_eq!(env.result_attrib()["digest"], digest.to_hex());
    common::assert_http_error!(
        notes::update_notes(app.clone(), "site".into(), String::new(), digest, &mut env),
        StatusCode::FORBIDDEN
    );
    Ok(())
}

#[tokio::test]
async fn notes_stay_hidden_without_folder_read() -> Result<(), Error> {
    let test = setup_with_notes()?;
    let app = &test.app;
    common::assert_http_error!(
        notes::get_notes(
            app.clone(),
            "site".into(),
            &mut common::rpcenv_as("other@pdm", app)
        ),
        StatusCode::FORBIDDEN
    );
    Ok(())
}

/// An access administrator reads the notes it may replace, whatever its folder grant.
#[tokio::test]
async fn access_admins_read_and_replace_notes_despite_no_access() -> Result<(), Error> {
    let test = setup_with_notes()?;
    let app = &test.app;
    let mut env = common::rpcenv_as("admin@pdm", app);
    assert_eq!(
        notes::get_notes(app.clone(), "site".into(), &mut env)?,
        MARKDOWN
    );
    let digest = ConfigDigest::from_slice(MARKDOWN);
    notes::update_notes(
        app.clone(),
        "site".into(),
        MARKDOWN.into(),
        digest,
        &mut env,
    )?;
    Ok(())
}

#[tokio::test]
async fn folder_config_and_catalog_never_carry_notes() -> Result<(), Error> {
    let test = setup_with_notes()?;
    let app = &test.app;
    let mut root = common::rpcenv();
    let catalog = serde_json::to_value(folders::list_folders(app.clone(), None, &mut root)?)?;
    let config = serde_json::to_value(folders::list_folders(
        app.clone(),
        Some("site".into()),
        &mut root,
    )?)?;
    assert_eq!(config[0]["comment"], "short summary");
    for value in [&catalog[0], &config[0]] {
        assert!(value.get("notes").is_none());
    }
    Ok(())
}

#[tokio::test]
async fn notes_never_survive_folder_path_reuse() -> Result<(), Error> {
    let test = setup_with_notes()?;
    let app = &test.app;
    let mut root = common::rpcenv();
    folders::remove_folder(app.clone(), "site".into(), None, &mut root)?;
    assert!(!notes_path(app).exists());
    folders::add_folder(app.clone(), site(), None, &mut root)?;
    assert_eq!(notes::get_notes(app.clone(), "site".into(), &mut root)?, "");
    Ok(())
}

#[tokio::test]
async fn equal_names_under_two_parents_keep_separate_notes() -> Result<(), Error> {
    let test = common::exclusive_app(common::TestApplication::new);
    let app = &test.app;
    let mut root = common::rpcenv();
    for path in ["vienna", "vienna/test", "berlin", "berlin/test"] {
        folders::add_folder(app.clone(), folder(path), None, &mut root)?;
    }
    let empty = ConfigDigest::from_slice([]);
    for site in ["vienna", "berlin"] {
        let path = format!("{site}/test");
        notes::update_notes(
            app.clone(),
            path.clone(),
            site.into(),
            empty.clone(),
            &mut root,
        )?;
    }
    let dir = app.product_config().config_dir();
    assert_eq!(
        fs::read_to_string(dir.join("folder-vienna+test.md"))?,
        "vienna"
    );
    for site in ["vienna", "berlin"] {
        assert_eq!(
            notes::get_notes(app.clone(), format!("{site}/test"), &mut root)?,
            site
        );
    }
    assert!(notes::get_notes(app.clone(), "test".into(), &mut root).is_err());
    Ok(())
}
