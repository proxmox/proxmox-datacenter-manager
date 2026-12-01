use std::fs;
use std::sync::Barrier;

use anyhow::Error;
use http::{Method, StatusCode};
use proxmox_access_control::acl;
use proxmox_router::RpcEnvironment;
use proxmox_section_config::typed::ApiSectionDataEntry;
use serde_json::json;

use pdm_api_types::ConfigDigest;
use pdm_api_types::folders::{DeletableFolderProperty, Folder, FolderListEntry, FolderUpdater};
use pdm_api_types::remotes::Remote;
use server::acl::PlacementPermissions;
use server::api::config::folders as api;
use server::context::PdmApplication;

pub mod common;

const ROOT: &str = "root@pam";
const OWNER: &str = "viewer@pdm";
const TOKEN: &str = "viewer@pdm!test";
const MANAGER: &str = "manager@pdm";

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

/// The folders `site` and `other`, with the remote `member` in `site`, `away` and `stay` in
/// `other`, and `unfiled` in neither.
fn filing_setup(app: &PdmApplication) -> Result<(), Error> {
    add(app, "site")?;
    add(app, "other")?;
    let remote = "\tauthid admin@test!pdm\n\tnodes 10.0.0.1\n\ttoken -\n";
    app.remote_config().write(Remote::parse_section_config(
        "test",
        &format!(
            "pve: member\n{remote}\tfolder site\n\n\
             pve: away\n\tauthid admin@test!away\n\tnodes 10.0.0.2\n\ttoken -\n\tfolder other\n\n\
             pve: stay\n{remote}\tfolder other\n\npve: unfiled\n{remote}"
        ),
    )?)
}

fn home(app: &PdmApplication, remote: &str) -> Result<Option<String>, Error> {
    Ok(app.remote_config().read()?.0[remote].folder.clone())
}

fn remotes_digest(app: &PdmApplication) -> Result<ConfigDigest, Error> {
    Ok(app.remote_config().read()?.1)
}

fn folders_digest(app: &PdmApplication) -> Result<ConfigDigest, Error> {
    Ok(pdm_config::folders::config(app.product_config())?.1)
}

#[derive(Default)]
struct UpdateArgs<'a> {
    comment: Option<&'a str>,
    delete: Option<Vec<DeletableFolderProperty>>,
    remotes: Option<Vec<String>>,
    digest: Option<ConfigDigest>,
    acl_digest: Option<ConfigDigest>,
    remotes_digest: Option<ConfigDigest>,
}

/// Move `remotes` into `folder` as `caller`, reviewed against the ACL revision `acl_digest`.
async fn move_into(
    app: &PdmApplication,
    caller: &str,
    folder: &str,
    remotes: &[&str],
    acl_digest: Option<ConfigDigest>,
) -> Result<(), Error> {
    update(
        app,
        caller,
        folder,
        UpdateArgs {
            remotes: Some(remotes.iter().map(|id| (*id).to_string()).collect()),
            acl_digest,
            ..Default::default()
        },
    )
    .await
}

/// Update `folder` as `caller` with named `args`.
async fn update(
    app: &PdmApplication,
    caller: &str,
    folder: &str,
    args: UpdateArgs<'_>,
) -> Result<(), Error> {
    let updater = FolderUpdater {
        comment: args.comment.map(str::to_owned),
    };
    let env = &mut common::rpcenv_as(caller, app);
    api::update_folder(
        app.clone(),
        folder.into(),
        updater,
        args.delete,
        args.remotes,
        args.digest,
        args.acl_digest,
        args.remotes_digest,
        env,
    )
    .await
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
    update(
        app,
        ROOT,
        "site",
        UpdateArgs {
            comment: Some("new"),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        read(app, ROOT, "site")?[0].folder.comment.as_deref(),
        Some("new")
    );
    update(
        app,
        ROOT,
        "site",
        UpdateArgs {
            delete: Some(vec![DeletableFolderProperty::Comment]),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(read(app, ROOT, "site")?[0].folder.comment, None);
    Ok(())
}

#[tokio::test]
async fn moving_remotes_in_is_all_or_nothing() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    filing_setup(app)?;
    let unchanged = remotes_digest(app)?;
    common::assert_http_error!(
        move_into(app, ROOT, "site", &["unfiled", "away", "gone"], None).await,
        StatusCode::NOT_FOUND,
        "no such remote 'gone'"
    );
    assert!(
        !app.product_config()
            .config_dir()
            .join(".remote-gone.lock")
            .exists(),
        "missing remote must not leave a lock file behind"
    );
    common::assert_http_error!(
        move_into(app, ROOT, "gone", &["unfiled"], None).await,
        StatusCode::NOT_FOUND,
        "no such folder 'gone'"
    );
    // mixing folder properties or digest with remote moves is refused before any write
    let (_, digest) = pdm_config::folders::config(app.product_config())?;
    common::assert_http_error!(
        update(
            app,
            ROOT,
            "site",
            UpdateArgs {
                comment: Some("new"),
                remotes: Some(vec!["unfiled".into()]),
                ..Default::default()
            },
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    common::assert_http_error!(
        update(
            app,
            ROOT,
            "site",
            UpdateArgs {
                remotes: Some(vec!["unfiled".into()]),
                digest: Some(digest),
                ..Default::default()
            },
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(remotes_digest(app)?, unchanged);
    assert_eq!(
        read(app, ROOT, "site")?[0].folder.comment.as_deref(),
        Some("site comment")
    );

    // over-limit remote lists are rejected before locking (covering form-encoded parameter paths
    // as well as JSON schema validation)
    let too_many: Vec<String> = (0..=pdm_api_types::folders::MAX_FOLDER_MOVE_REMOTES)
        .map(|i| format!("r{i}"))
        .collect();
    assert!(
        pdm_api_types::folders::FOLDER_REMOTES_SCHEMA
            .verify_json(&json!(too_many))
            .is_err()
    );
    common::assert_http_error!(
        update(
            app,
            ROOT,
            "site",
            UpdateArgs {
                remotes: Some(too_many),
                ..Default::default()
            },
        )
        .await,
        StatusCode::BAD_REQUEST,
        "cannot move more than 256 remotes"
    );

    move_into(app, ROOT, "site", &["unfiled", "away", "member"], None).await?;
    for remote in ["unfiled", "away", "member"] {
        assert_eq!(home(app, remote)?.as_deref(), Some("site"), "{remote}");
    }
    Ok(())
}

#[tokio::test]
async fn moving_remotes_in_needs_modify_on_each_of_them() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    filing_setup(app)?;
    let unchanged = remotes_digest(app)?;
    let grants = format!(
        "acl:0:/resource/unfiled:{MANAGER}:Administrator\n\
         acl:0:/resource/away:{MANAGER}:ResourceAuditor"
    );
    common::set_acl(&grants)?;
    common::assert_http_error!(
        move_into(app, MANAGER, "site", &["unfiled"], None).await,
        StatusCode::FORBIDDEN,
        "/access/acl"
    );
    common::set_acl(&format!(
        "{grants}\nacl:0:/access/acl:{MANAGER}:Administrator"
    ))?;
    common::assert_http_error!(
        move_into(app, MANAGER, "site", &["unfiled", "away"], None).await,
        StatusCode::FORBIDDEN,
        "/resource/away"
    );
    assert_eq!(remotes_digest(app)?, unchanged);
    move_into(app, MANAGER, "site", &["unfiled"], None).await?;
    assert_eq!(home(app, "unfiled")?.as_deref(), Some("site"));
    Ok(())
}

#[tokio::test]
async fn moving_remotes_in_needs_a_current_review_if_one_moves() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    filing_setup(app)?;
    let unchanged = remotes_digest(app)?;
    let (_, reviewed) = acl::config()?;
    common::set_acl(&format!("acl:1:/folder/site:{OWNER}:ResourceAuditor"))?;
    common::assert_http_error!(
        move_into(
            app,
            ROOT,
            "site",
            &["unfiled", "away"],
            Some(reviewed.clone())
        )
        .await,
        StatusCode::CONFLICT,
        "permissions changed since the move was reviewed"
    );
    assert_eq!(remotes_digest(app)?, unchanged);
    // nothing moves, so nothing was reviewed
    move_into(app, ROOT, "site", &["member"], Some(reviewed)).await?;
    move_into(app, ROOT, "site", &[], None).await?;
    assert_eq!(remotes_digest(app)?, unchanged);

    let (_, reviewed) = acl::config()?;
    move_into(app, ROOT, "site", &["unfiled", "away"], Some(reviewed)).await?;
    assert_eq!(home(app, "away")?.as_deref(), Some("site"));
    Ok(())
}

#[tokio::test]
async fn moving_remotes_in_locks_each_of_them_once() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    filing_setup(app)?;
    let lock = app.remote_config().lock_remote("away")?;
    assert!(
        move_into(app, ROOT, "site", &["unfiled", "away"], None)
            .await
            .is_err()
    );
    assert_eq!(home(app, "unfiled")?, None);
    drop(lock);
    move_into(app, ROOT, "site", &["away", "unfiled", "away"], None).await?;
    assert_eq!(home(app, "unfiled")?.as_deref(), Some("site"));
    assert_eq!(home(app, "away")?.as_deref(), Some("site"));
    Ok(())
}

#[tokio::test]
async fn moving_remotes_in_changes_only_their_folder() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    filing_setup(app)?;
    let (before, _) = app.remote_config().read()?;
    move_into(app, ROOT, "site", &["away", "unfiled"], None).await?;
    let (after, _) = app.remote_config().read()?;
    assert_eq!(after.len(), before.len());
    for (id, remote) in after.iter() {
        let mut expected = before[id].clone();
        if ["away", "unfiled"].contains(&id) {
            expected.folder = Some("site".into());
        }
        assert_eq!(*remote, expected, "{id}");
    }
    let placement = app.placement()?;
    let members = |folder| -> Result<Vec<String>, Error> {
        let mut members: Vec<_> = placement
            .members(folder)?
            .unwrap()
            .iter()
            .cloned()
            .collect();
        members.sort();
        Ok(members)
    };
    assert_eq!(members("site")?, ["away", "member", "unfiled"]);
    assert_eq!(members("other")?, ["stay"]);
    Ok(())
}

#[tokio::test]
async fn moving_remotes_in_writes_the_folder_only_for_its_own_changes() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    filing_setup(app)?;
    // written back, the sections would be separated by a single blank line
    fs::write(
        app.product_config()
            .config_dir()
            .join(pdm_config::folders::FILENAME),
        "folder: site\n\tcomment site comment\n\n\n\nfolder: other\n\tcomment other comment\n",
    )?;
    let unchanged = folders_digest(app)?;
    let remotes_unchanged = remotes_digest(app)?;
    let comment = |app| -> Result<Option<String>, Error> {
        Ok(read(app, ROOT, "site")?.remove(0).folder.comment)
    };

    let (_, reviewed) = acl::config()?;
    let current_remotes = remotes_digest(app)?;
    common::set_acl(&format!(
        "acl:0:/resource/unfiled:{MANAGER}:Administrator\n\
         acl:0:/access/acl:{MANAGER}:Administrator"
    ))?;
    common::assert_http_error!(
        update(
            app,
            ROOT,
            "site",
            UpdateArgs {
                remotes: Some(vec!["unfiled".into()]),
                acl_digest: Some(reviewed.clone()),
                remotes_digest: Some(current_remotes.clone()),
                ..Default::default()
            },
        )
        .await,
        StatusCode::CONFLICT
    );
    common::assert_http_error!(
        move_into(app, MANAGER, "site", &["unfiled", "away"], None).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(comment(app)?.as_deref(), Some("site comment"));
    assert_eq!(folders_digest(app)?, unchanged);
    assert_eq!(remotes_digest(app)?, remotes_unchanged);

    // a concurrent move of a remote changes remotes.cfg and refuses a stale remotes-digest
    let (_, fresh_acl) = acl::config()?;
    move_into(app, ROOT, "other", &["unfiled"], None).await?;
    common::assert_http_error!(
        update(
            app,
            ROOT,
            "site",
            UpdateArgs {
                remotes: Some(vec!["unfiled".into()]),
                acl_digest: Some(fresh_acl.clone()),
                remotes_digest: Some(current_remotes),
                ..Default::default()
            },
        )
        .await,
        StatusCode::CONFLICT,
        "remotes changed since the move was reviewed"
    );
    assert_eq!(home(app, "unfiled")?.as_deref(), Some("other"));

    let updated_remotes = remotes_digest(app)?;
    update(
        app,
        ROOT,
        "site",
        UpdateArgs {
            remotes: Some(vec!["unfiled".into()]),
            acl_digest: Some(fresh_acl),
            remotes_digest: Some(updated_remotes),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(home(app, "unfiled")?.as_deref(), Some("site"));
    assert_eq!(comment(app)?.as_deref(), Some("site comment"));
    assert_eq!(folders_digest(app)?, unchanged);

    update(
        app,
        ROOT,
        "site",
        UpdateArgs {
            comment: Some("new"),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(home(app, "away")?.as_deref(), Some("other"));
    assert_eq!(comment(app)?.as_deref(), Some("new"));
    Ok(())
}

#[tokio::test]
async fn the_folder_router_moves_remotes_for_access_admins() -> Result<(), Error> {
    let test = setup();
    let app = &test.app;
    filing_setup(app)?;
    let admits = || -> Result<bool, Error> {
        let info = PlacementPermissions::new(app)?;
        Ok(common::admits(
            &api::ROUTER,
            Method::PUT,
            &[],
            MANAGER,
            &info,
        ))
    };
    assert!(!admits()?);
    common::set_acl(&format!("acl:0:/access/acl:{MANAGER}:Administrator"))?;
    assert!(admits()?);

    let (_, reviewed) = acl::config()?;
    let params = json!({
        "folder": "site",
        "remotes": ["unfiled", "away"],
        "acl-digest": reviewed.to_hex(),
    });
    let env = &mut common::rpcenv_as(ROOT, app);
    common::call(&api::ROUTER, Method::PUT, &[], params, env).await?;
    assert_eq!(home(app, "unfiled")?.as_deref(), Some("site"));
    assert_eq!(home(app, "away")?.as_deref(), Some("site"));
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
