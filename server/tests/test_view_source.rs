use anyhow::Error;
use http::StatusCode;
use proxmox_router::cli::CliEnvironment;
use proxmox_section_config::typed::ApiSectionDataEntry;
use serde_json::json;

use pdm_api_types::remotes::Remote;
use pdm_api_types::views::ViewConfigEntry;
use server::api::config::{folders, views};
use server::context::PdmApplication;

pub mod common;

/// Folders `west` with the subfolder `child`, and `other`; the remote `site` filed into
/// `west/child`.
fn setup() -> Result<common::ExclusiveApp, Error> {
    let test = common::exclusive_app(common::TestApplication::new);
    let app = &test.app;
    std::fs::write(
        app.product_config().config_dir().join("folders.cfg"),
        "folder: west\n\nfolder: west/child\n\nfolder: other\n",
    )?;
    app.remote_config().write(Remote::parse_section_config(
        "test",
        "pve: site\n    authid root@pam!pdm\n    nodes 192.0.2.1\n    token -\n\
         \tfolder west/child\n",
    )?)?;
    Ok(test)
}

/// The view `ops` with the source `other`, editable by `editor@pdm` without any folder right.
fn add_ops_view(app: &PdmApplication) -> Result<CliEnvironment, Error> {
    common::set_acl("acl:0:/view/ops:editor@pdm:Administrator")?;
    let view =
        serde_json::from_value(json!({"id":"ops", "source-folder":"other", "include-all":true}))?;
    views::add_view(app.clone(), view, None, &mut root(app))?;
    Ok(common::rpcenv_as("editor@pdm", app))
}

fn root(app: &PdmApplication) -> CliEnvironment {
    common::rpcenv_as("root@pam", app)
}

fn clear_source(app: &PdmApplication, env: &mut CliEnvironment) -> Result<(), Error> {
    views::update_view(
        app.clone(),
        "ops".into(),
        Default::default(),
        Some(vec![views::DeletableProperty::SourceFolder]),
        None,
        env,
    )
}

#[tokio::test]
async fn source_folder_bounds_view_matching() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let placement = app.placement()?;
    let path = app.product_config().config_dir().join("views.cfg");
    for (source, inside) in [
        ("west", true),
        ("west/child", true),
        ("other", false),
        ("missing", false),
    ] {
        for include in ["include-all true", "include tag=production"] {
            std::fs::write(
                &path,
                format!("view: ops\n    source-folder {source}\n    {include}\n"),
            )?;
            let view = server::views::get_view(app, "ops", &placement)?;
            let guest = serde_json::from_value(
                json!({"type":"pve-qemu", "id":"remote/site/guest/100", "vmid":100, "node":"pve", "name":"vm", "tags":["production"], "status":"running", "disk":0, "maxdisk":0,"maxcpu":1.0,"cpu":0.0,"mem":0,"maxmem":0,"pool":"","template":false,"uptime":0}),
            )?;
            assert_eq!(view.resource_matches("site", &guest), inside);
            assert_eq!(view.can_skip_remote("site"), !inside);
            assert_eq!(
                view.is_node_included("site", "pve"),
                inside && include.starts_with("include-all")
            );
            assert!(!view.resource_matches("unfiled", &guest));
            assert!(view.can_skip_remote("unfiled"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn source_stays_hidden_from_editors_without_folder_read() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let mut editor = add_ops_view(app)?;
    let hidden_source = views::read_view(app.clone(), "ops".into(), &mut editor)?;
    assert!(hidden_source.source_folder.is_none());
    assert!(
        views::get_views(app.clone(), &mut editor)?[0]
            .source_folder
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn layout_update_keeps_the_hidden_source() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let mut editor = add_ops_view(app)?;
    views::update_view(
        app.clone(),
        "ops".into(),
        serde_json::from_value(json!({"layout":""}))?,
        None,
        None,
        &mut editor,
    )?;
    let (config, _) = pdm_config::views::config(app.product_config())?;
    let ViewConfigEntry::View(saved) = &config["ops"];
    assert_eq!(saved.source_folder.as_deref(), Some("other"));
    Ok(())
}

#[tokio::test]
async fn clearing_the_source_needs_the_right_to_add_views() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let mut editor = add_ops_view(app)?;
    common::assert_http_error!(clear_source(app, &mut editor), StatusCode::FORBIDDEN);
    common::set_acl("acl:1:/view:editor@pdm:Administrator")?;
    clear_source(app, &mut editor)?;
    Ok(())
}

#[tokio::test]
async fn setting_a_source_needs_folder_read() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let mut editor = add_ops_view(app)?;
    common::set_acl("acl:1:/view:editor@pdm:Administrator")?;
    for id in ["west", "missing"] {
        let updater = serde_json::from_value(json!({"source-folder":id}))?;
        common::assert_http_error!(
            views::update_view(app.clone(), "ops".into(), updater, None, None, &mut editor),
            StatusCode::FORBIDDEN
        );
    }
    Ok(())
}

#[tokio::test]
async fn folders_cannot_be_removed_while_a_view_uses_them() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    add_ops_view(app)?;
    common::assert_http_error!(
        folders::remove_folder(app.clone(), "other".into(), None, &mut root(app)),
        StatusCode::CONFLICT
    );
    clear_source(app, &mut root(app))?;
    folders::remove_folder(app.clone(), "other".into(), None, &mut root(app))?;
    Ok(())
}
