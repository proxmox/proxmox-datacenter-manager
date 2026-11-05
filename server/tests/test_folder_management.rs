use std::fs;
use std::sync::Barrier;

use anyhow::Error;
use http::{Method, StatusCode};
use proxmox_access_control::acl;
use proxmox_router::RpcEnvironment;
use proxmox_section_config::typed::ApiSectionDataEntry;
use serde_json::json;

use pdm_api_types::folders::{DeletableFolderProperty, Folder, FolderListEntry, FolderUpdater};
use pdm_api_types::remotes::Remote;
use server::api::config::folders as api;
use server::context::PdmApplication;

pub mod common;

const ROOT: &str = "root@pam";
const OWNER: &str = "viewer@pdm";
const TOKEN: &str = "viewer@pdm!test";

fn setup() -> common::ExclusiveApp {
    common::exclusive_app(common::TestApplication::new)
}

/// Let the ACL API find the owner and its token as recipients.
fn add_users() -> Result<(), Error> {
    fs::write(
        common::test_setup().join("user.cfg"),
        format!("user: {OWNER}\n\ntoken: {TOKEN}\n"),
    )?;
    Ok(())
}

fn add(app: &PdmApplication, path: &str) -> Result<(), Error> {
    api::add_folder(
        app.clone(),
        Folder {
            path: path.into(),
            comment: Some(format!("{path} comment")),
        },
        None,
        &mut common::rpcenv_as(ROOT, app),
    )
}

fn remove(app: &PdmApplication, path: &str) -> Result<(), Error> {
    api::remove_folder(
        app.clone(),
        path.into(),
        None,
        &mut common::rpcenv_as(ROOT, app),
    )
}

fn read(app: &PdmApplication, caller: &str, path: &str) -> Result<Vec<FolderListEntry>, Error> {
    api::list_folders(
        app.clone(),
        Some(path.into()),
        &mut common::rpcenv_as(caller, app),
    )
}

fn folder_exists(app: &PdmApplication, path: &str) -> Result<bool, Error> {
    Ok(app.placement()?.folders()?.0.contains(path))
}

fn file_remotes(app: &PdmApplication, remotes: &[(&str, &str)]) -> Result<(), Error> {
    let raw: String = remotes
        .iter()
        .map(|(id, folder)| {
            format!(
                "pve: {id}\n\tauthid admin@test!pdm\n\tnodes 10.0.0.1\n\ttoken -\n\
                 \tfolder {folder}\n\n"
            )
        })
        .collect();
    app.remote_config()
        .write(Remote::parse_section_config("test", &raw)?)
}

fn acl_has(path: &[&str]) -> Result<bool, Error> {
    Ok(acl::config()?.0.node(path).is_some())
}

/// Grant or revoke `ResourceAuditor` on `path` for `recipient` through the ACL API.
async fn put(
    app: &PdmApplication,
    caller: &str,
    path: &str,
    recipient: &str,
    delete: bool,
) -> Result<(), Error> {
    common::call(
        &server::api::access::ROUTER,
        Method::PUT,
        &["acl"],
        json!({"path":path,"auth-id":recipient,"role":"ResourceAuditor","delete":delete}),
        &mut common::rpcenv_as(caller, app),
    )
    .await?;
    Ok(())
}

#[test]
fn acl_put_runs_in_the_privileged_daemon() {
    let method = server::api::access::ROUTER
        .find_method(&["acl"], Method::PUT, &mut Default::default())
        .unwrap();
    assert!(method.protected);
}

#[tokio::test]
async fn acl_put_refuses_unreadable_folders_before_revealing_missing_ones() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    add_users()?;
    common::assert_http_error!(
        put(app, OWNER, "/folder/missing", TOKEN, false).await,
        StatusCode::FORBIDDEN
    );
    common::assert_http_error!(
        put(app, ROOT, "/folder/missing", TOKEN, false).await,
        StatusCode::NOT_FOUND
    );
    Ok(())
}

#[tokio::test]
async fn acl_put_takes_canonical_paths_of_existing_folders() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    add_users()?;
    for path in ["site", "site/a", "site/a/b"] {
        add(app, path)?;
    }
    for path in [
        "/folder",
        "/folder//site",
        "/folder/site/",
        "/folder/site/a/b/c",
    ] {
        assert!(put(app, ROOT, path, TOKEN, false).await.is_err(), "{path}");
    }
    put(app, ROOT, "/folder/site/a/b", TOKEN, false).await?;
    assert!(acl_has(&["folder", "site", "a", "b"])?);
    Ok(())
}

#[tokio::test]
async fn folder_grants_need_folder_read_and_reach_own_tokens_only() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    add_users()?;
    add(app, "hidden")?;
    add(app, "hidden/site")?;
    common::assert_http_error!(
        put(app, OWNER, "/folder/hidden/site", TOKEN, false).await,
        StatusCode::FORBIDDEN
    );
    put(app, ROOT, "/folder/hidden/site", OWNER, false).await?;
    put(app, OWNER, "/folder/hidden/site", TOKEN, false).await?;
    assert!(
        put(app, OWNER, "/folder/hidden/site", "another@pdm!test", false)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn delegated_token_sees_ancestors_without_their_details() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    add_users()?;
    add(app, "hidden")?;
    add(app, "hidden/site")?;
    common::set_acl(&format!(
        "acl:1:/folder/hidden/site:{OWNER}:ResourceAuditor\n\
         acl:1:/folder/hidden/site:{TOKEN}:ResourceAuditor"
    ))?;
    let env = &mut common::rpcenv_as(TOKEN, app);
    let catalog = api::list_folders(app.clone(), None, env)?;
    // the digest covers folders the token cannot see
    assert!(env.result_attrib().get("digest").is_none());
    assert_eq!(catalog.len(), 2);
    assert_eq!(catalog[0].folder.path, "hidden");
    assert!(catalog[0].ancestor_only && catalog[0].folder.comment.is_none());
    assert!(!catalog[1].ancestor_only);
    assert_eq!(
        catalog[1].folder.comment.as_deref(),
        Some("hidden/site comment")
    );
    assert_eq!(read(app, TOKEN, "hidden/site")?, catalog[1..]);
    common::assert_http_error!(read(app, TOKEN, "hidden"), StatusCode::FORBIDDEN);

    add(app, "hidden-b")?;
    let env = &mut common::rpcenv_as(ROOT, app);
    let all = api::list_folders(app.clone(), None, env)?;
    assert!(env.result_attrib()["digest"].is_string());
    let paths: Vec<_> = all.iter().map(|entry| entry.folder.path.as_str()).collect();
    assert_eq!(paths, ["hidden", "hidden/site", "hidden-b"]);
    Ok(())
}

#[tokio::test]
async fn stale_and_invalid_grants_can_be_deleted() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    add_users()?;
    let mut tree = acl::AclTree::from_raw(&format!(
        "acl:1:/folder/site:{OWNER}:ResourceAuditor\nacl:1:/folder/site:{TOKEN}:ResourceAuditor"
    ))?;
    for path in ["/folder", "/folder/retired/a/b/c"] {
        tree.insert_user_role(path, &TOKEN.parse()?, "ResourceAuditor", true);
    }
    acl::save_config(&tree)?;
    put(app, OWNER, "/folder", TOKEN, true).await?;
    put(app, OWNER, "/folder/retired/a/b/c", TOKEN, true).await?;
    assert!(acl_has(&["folder", "site"])?);
    assert!(!acl_has(&["folder", "retired"])?);
    Ok(())
}

#[tokio::test]
async fn removal_refuses_folders_with_subfolders_or_filed_remotes() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    add(app, "hidden")?;
    add(app, "hidden/site")?;
    common::assert_http_error!(remove(app, "hidden"), StatusCode::CONFLICT, "subfolders");
    file_remotes(app, &[("filed", "hidden/site")])?;
    common::assert_http_error!(remove(app, "hidden/site"), StatusCode::CONFLICT, "remotes");
    app.remote_config().write(Default::default())?;
    remove(app, "hidden/site")?;
    assert!(!folder_exists(app, "hidden/site")?);
    assert!(folder_exists(app, "hidden")?);
    Ok(())
}

#[tokio::test]
async fn removal_scrubs_the_folder_grants_only() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    add(app, "europe")?;
    add(app, "europe/site")?;
    common::set_acl(&format!(
        "acl:1:/folder/europe:{TOKEN}:ResourceAuditor\n\
         acl:1:/folder/europe/site:{TOKEN}:ResourceAuditor"
    ))?;
    remove(app, "europe/site")?;
    assert!(!acl_has(&["folder", "europe", "site"])?);
    assert!(acl_has(&["folder", "europe"])?);
    Ok(())
}

#[tokio::test]
async fn adding_needs_a_new_path_below_an_existing_parent() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    common::set_acl(&format!(
        "acl:1:/folder/missing/site:{TOKEN}:ResourceAuditor"
    ))?;
    let err = add(app, "missing/site").unwrap_err();
    assert!(
        format!("{err:#}").contains("parent folder 'missing' of 'missing/site' does not exist"),
        "{err:#}"
    );
    assert!(acl_has(&["folder", "missing", "site"])?);
    for path in ["a", "a/b", "a/b/c"] {
        add(app, path)?;
    }
    assert!(add(app, "a/b/c/d").is_err());
    common::assert_http_error!(add(app, "a/b"), StatusCode::CONFLICT, "already exists");
    Ok(())
}

#[tokio::test]
async fn reusing_a_folder_path_scrubs_stale_grants() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    common::set_acl(&format!("acl:1:/folder/site:{TOKEN}:ResourceAuditor"))?;
    add(app, "site")?;
    assert!(!acl_has(&["folder", "site"])?);
    Ok(())
}

#[tokio::test]
async fn equal_names_under_two_parents_are_separate_folders() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    for path in ["vienna", "vienna/test", "berlin", "berlin/test"] {
        add(app, path)?;
    }
    file_remotes(app, &[("wien", "vienna/test"), ("spree", "berlin/test")])?;
    common::set_acl(&format!(
        "acl:1:/folder/vienna/test:{OWNER}:ResourceAuditor"
    ))?;
    let catalog = api::list_folders(app.clone(), None, &mut common::rpcenv_as(OWNER, app))?;
    let paths: Vec<_> = catalog.iter().map(|e| e.folder.path.as_str()).collect();
    assert_eq!(paths, ["vienna", "vienna/test"]);
    let access = server::acl::Access::for_caller(OWNER.parse()?, app)?;
    assert!(access.may_audit(&["resource", "wien"]));
    assert!(!access.may_audit(&["resource", "spree"]));
    common::assert_http_error!(read(app, OWNER, "berlin/test"), StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn updates_change_the_comment_only() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    add(app, "site")?;
    let mut root = common::rpcenv_as(ROOT, app);
    let mut update = |comment: Option<&str>, delete| {
        let updater = FolderUpdater {
            comment: comment.map(str::to_owned),
        };
        api::update_folder(app.clone(), "site".into(), updater, delete, None, &mut root)
    };
    update(Some("new"), None)?;
    assert_eq!(
        read(app, ROOT, "site")?[0].folder.comment.as_deref(),
        Some("new")
    );
    update(None, Some(vec![DeletableFolderProperty::Comment]))?;
    assert_eq!(read(app, ROOT, "site")?[0].folder.comment, None);
    Ok(())
}

#[tokio::test]
async fn folder_changes_fail_when_grants_cannot_be_scrubbed() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    let dir = common::test_setup();
    add_users()?;
    add(app, "hidden")?;
    put(app, ROOT, "/folder/hidden", TOKEN, false).await?;

    // A directory in place of the lock file makes taking the ACL lock fail.
    drop(acl::lock_config()?);
    let lock = dir.join(".acl.lck");
    fs::rename(&lock, dir.join("saved-lock"))?;
    fs::create_dir(&lock)?;
    let added = add(app, "site");
    let removed = remove(app, "hidden");
    fs::remove_dir(&lock)?;
    fs::rename(dir.join("saved-lock"), lock)?;

    assert!(added.is_err());
    assert!(!folder_exists(app, "site")?);
    // The folder goes before its grants, which then apply to nothing until a new folder at the
    // same path removes them.
    assert!(removed.is_err());
    assert!(!folder_exists(app, "hidden")?);
    assert!(acl_has(&["folder", "hidden"])?);
    add(app, "hidden")?;
    assert!(!acl_has(&["folder", "hidden"])?);
    Ok(())
}

#[tokio::test]
async fn concurrent_removal_and_grant_leave_no_grant_behind() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    add_users()?;
    add(app, "site")?;
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        let write = scope.spawn(|| {
            barrier.wait();
            futures::executor::block_on(put(app, ROOT, "/folder/site", TOKEN, false))
        });
        barrier.wait();
        remove(app, "site")?;
        if let Err(err) = write.join().unwrap() {
            assert_eq!(
                err.downcast_ref::<proxmox_router::HttpError>()
                    .unwrap()
                    .code,
                StatusCode::NOT_FOUND
            );
        }
        Ok::<_, Error>(())
    })?;
    assert!(!acl_has(&["folder", "site"])?);
    Ok(())
}
