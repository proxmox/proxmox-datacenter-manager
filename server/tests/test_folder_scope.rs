use anyhow::Error;
use http::{Method, StatusCode};
use proxmox_router::cli::CliEnvironment;
use proxmox_section_config::typed::ApiSectionDataEntry;
use pve_api_types::{ClusterResource, ClusterResourceKind};
use serde_json::json;

use pdm_api_types::remotes::Remote;
use server::api::{pve, remotes, resources};
use server::context::PdmApplication;
use server::remote_tasks::{get_cache, task_cache::TaskCacheItem};

pub mod common;

common::test_pve_client!(ScopeClient {
    async fn cluster_resources(&self, _: Option<ClusterResourceKind>) -> Result<Vec<ClusterResource>, proxmox_client::Error> {
        self.state().set("queried", &true);
        if self.remote() != "inside" {
            return Err(proxmox_client::Error::Client("offline".into()));
        }
        Ok([100, 101].map(|vmid| serde_json::from_value(json!({"id":format!("qemu/{vmid}"), "type":"qemu", "vmid":vmid, "node":"inside-node-0", "status":"running"})).unwrap()).into())
    }
});

/// Folders `west` with the subfolder `child`, and `east`. `reader@pdm` audits `west` without guest
/// 101 of `inside`, and the remote `outside` directly.
fn setup() -> Result<common::ExclusiveApp, Error> {
    let test = common::exclusive_app(|| {
        common::TestApplication::new()
            .with_pve_remote("inside", Default::default(), ScopeClient)
            .with_pve_remote("failed", Default::default(), ScopeClient)
            .with_pve_remote("outside", Default::default(), ScopeClient)
    });
    let app = &test.app;
    std::fs::write(
        app.product_config().config_dir().join("folders.cfg"),
        "folder: west\n\nfolder: west/child\n\nfolder: east\n",
    )?;
    let mut raw = String::new();
    for (id, folder, disabled) in [
        ("inside", "west/child", false),
        ("failed", "west", false),
        ("disabled", "west", true),
        ("outside", "east", false),
    ] {
        raw.push_str(&format!("pve: {id}\n    nodes 192.0.2.1\n    authid root@pam!pdm\n    token -\n    folder {folder}\n    disable {disabled}\n\n"));
    }
    app.remote_config()
        .write(Remote::parse_section_config("test", &raw)?)?;
    common::set_acl(
        "acl:1:/folder/west:reader@pdm:ResourceAuditor\nacl:1:/resource/inside/guest/101:reader@pdm:NoAccess\nacl:1:/resource/outside:reader@pdm:ResourceAuditor",
    )?;
    Ok(test)
}

fn reader(app: &PdmApplication) -> CliEnvironment {
    common::rpcenv_as("reader@pdm", app)
}

/// A folder read never fetches from a remote outside the folder, even one the reader audits.
fn assert_outside_not_queried(test: &common::ExclusiveApp) {
    let outside = test.factory.remote_state("outside");
    assert!(outside.get::<bool>("queried").is_none());
}

/// Fill the task cache with only these tasks: two of guest 100 and one of the hidden guest 101 on
/// `inside`, one on `outside` and one on `disabled`.
fn install_tasks(app: &PdmApplication) -> Result<(), Error> {
    let dir = app.product_config().cache_dir().join("remote-tasks");
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    std::fs::create_dir_all(&dir)?;
    let tasks = [
        ("inside", 100),
        ("outside", 100),
        ("inside", 100),
        ("inside", 101),
        ("disabled", 100),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (remote, vmid))| {
        let start = 1000 + i as i64;
        Ok::<_, Error>(TaskCacheItem {
            upid: format!(
                "{remote}!UPID:pve:00039E4D:002638B8:{start:08X}:qmstart:{vmid}:root@pam:"
            )
            .parse()?,
            starttime: start,
            endtime: Some(start + 1),
            status: Some("OK".into()),
            migration_target: None,
        })
    })
    .collect::<Result<Vec<_>, _>>()?;
    get_cache()
        .write()?
        .update(tasks, &Default::default(), Default::default())?;
    Ok(())
}

#[tokio::test]
async fn folder_status_counts_audited_guests_and_reports_failed_remotes() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let status = resources::get_status(
        3600,
        None,
        Some("west".into()),
        &mut reader(app),
        app.clone(),
    )
    .await?;
    assert_eq!(status.qemu.running, 1);
    assert_eq!(
        status
            .failed_remotes_list
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>(),
        ["failed"]
    );
    assert_outside_not_queried(&test);
    Ok(())
}

#[tokio::test]
async fn folder_resource_list_keeps_guest_acl() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let list = resources::get_resources(
        3600,
        None,
        Some("+folder:west".into()),
        None,
        Some("west".into()),
        &mut reader(app),
        app.clone(),
    )
    .await?;
    assert_eq!(list.len(), 2);
    assert_eq!(
        list.iter()
            .find(|r| r.remote == "inside")
            .unwrap()
            .resources
            .len(),
        1
    );
    assert_outside_not_queried(&test);
    Ok(())
}

#[tokio::test]
async fn folder_parameter_rejects_other_folder_or_view_filters() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    for (search, view) in [
        ("folder:east", None),
        ("view:ops", None),
        ("folder:west", Some("ops".into())),
    ] {
        common::assert_http_error!(
            resources::get_resources(
                3600,
                None,
                Some(search.into()),
                view,
                Some("west".into()),
                &mut reader(app),
                app.clone()
            )
            .await,
            StatusCode::BAD_REQUEST
        );
    }
    assert_outside_not_queried(&test);
    Ok(())
}

#[tokio::test]
async fn unreadable_and_missing_folders_look_alike_to_readers() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    for folder in ["east", "missing"] {
        common::assert_http_error!(
            resources::get_status(
                3600,
                None,
                Some(folder.into()),
                &mut reader(app),
                app.clone()
            )
            .await
            .map(|_| ()),
            StatusCode::FORBIDDEN
        );
    }
    common::assert_http_error!(
        resources::get_status(
            0,
            None,
            Some("missing".into()),
            &mut common::rpcenv_as("root@pam", app),
            app.clone()
        )
        .await
        .map(|_| ()),
        StatusCode::NOT_FOUND
    );
    assert_outside_not_queried(&test);
    Ok(())
}

/// Access administrators read every folder, so the reads of its page open, while the rows stay
/// limited to what they audit directly.
#[tokio::test]
async fn access_admins_open_folder_reads_without_folder_audit() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    install_tasks(app)?;
    common::set_acl("acl:1:/access:useradm@pdm:Administrator")?;
    let env = &mut common::rpcenv_as("useradm@pdm", app);
    let status = resources::get_status(3600, None, Some("west".into()), env, app.clone()).await?;
    assert_eq!(status.qemu.running, 0);
    assert!(status.failed_remotes_list.is_empty());
    assert!(remotes::list_remotes(Some("west".into()), env, app.clone())?.is_empty());
    for (router, path) in [
        (&remotes::ROUTER, &["status"][..]),
        (&remotes::ROUTER, &["tasks", "list"][..]),
        (&pve::ROUTER, &["firewall", "status"][..]),
    ] {
        let rows = common::call(router, Method::GET, path, json!({"folder":"west"}), env).await?;
        assert_eq!(rows, json!([]), "{path:?}");
    }
    assert_outside_not_queried(&test);
    Ok(())
}

#[tokio::test]
async fn remote_lists_stay_inside_the_folder() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let env = &mut reader(app);
    let remotes = remotes::list_remotes(Some("west".into()), env, app.clone())?;
    assert_eq!(remotes.len(), 3);
    assert!(remotes.iter().all(|r| r.id != "outside"));
    for (router, path) in [
        (&remotes::ROUTER, &["status"][..]),
        (&pve::ROUTER, &["firewall", "status"][..]),
    ] {
        let rows = common::call(router, Method::GET, path, json!({"folder":"west"}), env).await?;
        let ids = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["remote"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 2, "{path:?}");
        assert!(ids.contains(&"inside") && ids.contains(&"failed"));
    }
    let updates = common::call(
        &remotes::ROUTER,
        Method::GET,
        &["updates", "summary"],
        json!({"folder":"west"}),
        env,
    )
    .await?;
    let updates = updates["remotes"].as_object().unwrap();
    assert_eq!(updates.len(), 2);
    assert!(updates.contains_key("inside") && updates.contains_key("failed"));
    assert_outside_not_queried(&test);
    Ok(())
}

#[tokio::test]
async fn folder_task_pages_filter_before_pagination() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    install_tasks(app)?;
    let rows = common::call(
        &remotes::ROUTER,
        Method::GET,
        &["tasks", "list"],
        json!({"folder":"west", "start":1, "limit":1}),
        &mut reader(app),
    )
    .await?;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["starttime"], 1000);
    assert_outside_not_queried(&test);
    Ok(())
}

#[tokio::test]
async fn folder_task_statistics_count_only_audited_tasks() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    install_tasks(app)?;
    let stats = common::call(
        &remotes::ROUTER,
        Method::GET,
        &["tasks", "statistics"],
        json!({"folder":"west"}),
        &mut reader(app),
    )
    .await?;
    assert_eq!(stats["by-remote"].as_object().unwrap().len(), 1);
    assert_eq!(stats["by-remote"]["inside"]["ok"], 2);
    assert_outside_not_queried(&test);
    Ok(())
}

/// A folder refresh of the task cache selects the folder's enabled remotes the user may modify, and
/// refuses based on these alone, not on remotes elsewhere.
#[tokio::test]
async fn folder_task_refresh_selects_modifiable_members() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    common::set_acl(
        "acl:1:/folder/west:op@pdm:Administrator\n\
         acl:1:/folder/west:off@pdm:ResourceAuditor\n\
         acl:1:/resource/disabled:off@pdm:Administrator\n\
         acl:1:/resource/outside:off@pdm:Administrator\n\
         acl:1:/folder/west:far@pdm:ResourceAuditor\n\
         acl:1:/resource/outside:far@pdm:Administrator",
    )?;
    let refresh = |user: &str, params| {
        let mut env = common::rpcenv_as(user, app);
        async move {
            common::call(
                &remotes::ROUTER,
                Method::POST,
                &["tasks", "refresh"],
                params,
                &mut env,
            )
            .await
        }
    };

    common::assert_http_error!(
        refresh("op@pdm", json!({"folder": "west", "remotes": ["inside"]})).await,
        StatusCode::BAD_REQUEST,
        "either remotes or a folder"
    );
    // the only remote the user may refresh is outside of the folder
    common::assert_http_error!(
        refresh("far@pdm", json!({"folder": "west"})).await,
        StatusCode::FORBIDDEN
    );
    // the only remote in the folder the user may refresh is disabled, one outside of it is not
    common::assert_http_error!(
        refresh("off@pdm", json!({"folder": "west"})).await,
        StatusCode::BAD_REQUEST,
        "no enabled remotes"
    );
    let upid = refresh("op@pdm", json!({"folder": "west"})).await?;
    assert!(
        upid.as_str()
            .is_some_and(|upid| upid.contains("refresh-remote-tasks"))
    );
    Ok(())
}
