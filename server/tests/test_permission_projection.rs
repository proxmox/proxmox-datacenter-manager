use anyhow::Error;
use http::StatusCode;
use proxmox_access_control::acl;
use proxmox_section_config::typed::ApiSectionDataEntry;

use pdm_api_types::permission_projection::{PermissionProjection, PlacementSource};
use pdm_api_types::remotes::Remote;
use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_POWER_MANAGEMENT, PRIVILEGES};
use server::acl::Access;
use server::api::access::{list_permissions, permission_projection};
use server::context::PdmApplication;

pub mod common;

const USERS: [&str; 5] = ["root@pam", "ops@pdm", "child@pdm", "view@pdm", "fleet@pdm"];

/// Folders `west` with the subfolders `child` and `denied`, and `secret-site`. The remote `site-1`
/// is filed in `west/child`, `site-10` in `secret-site`, and `unfiled` in none. `other@pdm` has
/// entries on guests that the other users must not learn about.
fn setup() -> Result<common::ExclusiveApp, Error> {
    let test = common::exclusive_app(common::TestApplication::new);
    let app = &test.app;
    std::fs::write(
        app.product_config().config_dir().join("folders.cfg"),
        "folder: west\n\nfolder: west/child\n\nfolder: west/denied\n\nfolder: secret-site\n",
    )?;
    let mut raw = String::new();
    for (id, folder) in [
        ("site-1", Some("west/child")),
        ("site-10", Some("secret-site")),
        ("unfiled", None),
    ] {
        raw.push_str(&format!(
            "pve: {id}\n    nodes 192.0.2.1\n    authid root@pam!pdm\n    token -\n"
        ));
        if let Some(folder) = folder {
            raw.push_str(&format!("    folder {folder}\n"));
        }
        raw.push('\n');
    }
    app.remote_config()
        .write(Remote::parse_section_config("test", &raw)?)?;
    common::set_acl(
        "acl:1:/folder/west:ops@pdm:ResourceOperator\n\
         acl:1:/folder/west/denied:ops@pdm:NoAccess\n\
         acl:0:/resource/site-1/guest:ops@pdm:NoAccess\n\
         acl:0:/resource/site-1/guest/100:ops@pdm:ResourceAuditor\n\
         acl:1:/resource/site-1/node/pve/system:ops@pdm:NoAccess\n\
         acl:0:/resource/unfiled/guest/101:child@pdm:ResourceAuditor\n\
         acl:1:/view/overview:view@pdm:ResourceAuditor\n\
         acl:1:/system:ops@pdm:ResourceAuditor\n\
         acl:1:/resource/site-10/guest/98765:other@pdm:Administrator\n\
         acl:1:/resource/site-1/guest/87654:other@pdm:NoAccess\n\
         acl:1:/resource:fleet@pdm:ResourceOperator\n\
         acl:1:/folder/secret-site:fleet@pdm:NoAccess\n\
         acl:1:/resource/site-1:ops@pdm!token:ResourceOperator",
    )?;
    Ok(test)
}

fn projection(user: &str, app: &PdmApplication) -> Result<PermissionProjection, Error> {
    permission_projection(&common::rpcenv_as(user, app), app.clone())
}

fn audits_inventory(projection: &PermissionProjection) -> bool {
    projection.any_below(&["resource"]) & PRIV_RESOURCE_AUDIT != 0
}

#[tokio::test]
async fn projection_matches_the_server_walks() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let named = PRIVILEGES.iter().fold(0, |mask, (_, bit)| mask | bit);
    for user in USERS {
        let access = Access::for_caller(user.parse()?, app)?;
        let projection = projection(user, app)?;
        for path in [
            "/",
            "/access/acl",
            "/system/network",
            "/view/overview",
            "/resource",
            "/resource/site-1",
            "/resource/site-1/guest",
            "/resource/site-1/guest/100",
            "/resource/site-1/guest/211",
            "/resource/site-1/node/pve",
            "/resource/site-1/node/pve/system",
            "/resource/site-10/guest/100",
            "/resource/unfiled/guest/101",
            "/folder/west",
            "/folder/west/child",
            "/folder/west/denied",
            "/folder/secret-site",
        ] {
            let parts = acl::split_acl_path(path);
            assert_eq!(
                projection.effective(&[path]),
                access.privs(&parts) & named,
                "{user} {path}"
            );
            for (_, bit) in PRIVILEGES {
                assert_eq!(
                    projection.any_below(&[path]) & bit != 0,
                    access.any_below(&parts, *bit)?,
                    "{user} {path} below {bit}"
                );
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn projection_resolves_unlisted_paths_from_listed_ones() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    for user in USERS {
        let projection = projection(user, app)?;
        for path in ["resource/guessed/guest/100", "folder/west/missing"] {
            assert_eq!(projection.effective(&[path]), 0, "{user} {path}");
        }
    }
    let ops = projection("ops@pdm", app)?;
    assert_ne!(ops.effective(&["folder/west/child"]), 0);
    for denied in ["folder/west/denied", "folder/west/missing"] {
        assert_eq!(ops.effective(&[denied]), 0, "{denied}");
        assert_eq!(ops.any_below(&[denied]), 0, "{denied}");
    }
    assert_eq!(ops.effective(&["resource/site-1", "guest"]), 0);
    assert_ne!(
        ops.effective(&["resource", "site-1/guest/211"]) & PRIV_RESOURCE_POWER_MANAGEMENT,
        0
    );
    assert!(audits_inventory(&projection("child@pdm", app)?));
    assert!(!audits_inventory(&projection("view@pdm", app)?));
    Ok(())
}

#[tokio::test]
async fn projection_names_no_foreign_objects_or_users() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    for user in USERS {
        let wire = serde_json::to_string(&projection(user, app)?)?;
        assert!(!wire.contains("98765") && !wire.contains("87654"));
        assert!(!wire.contains("@pdm"));
        if user != "root@pam" {
            assert!(!wire.contains("site-10") && !wire.contains("secret-site"));
        }
        match user {
            "ops@pdm" | "view@pdm" => assert!(!wire.contains("unfiled")),
            "child@pdm" => assert!(!wire.contains("site-1")),
            _ => (),
        }
    }
    Ok(())
}

#[tokio::test]
async fn projection_refuses_api_tokens() -> Result<(), Error> {
    let test = setup()?;
    let err = projection("ops@pdm!token", &test.app).unwrap_err();
    assert!(err.to_string().contains("?path="));
    assert_eq!(
        err.downcast_ref::<proxmox_router::HttpError>()
            .unwrap()
            .code,
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

#[tokio::test]
async fn tokens_list_their_permissions_on_a_path() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let path = "/resource/site-1/guest/100";
    let env = common::rpcenv_as("ops@pdm!token", app);
    let details = list_permissions(None, Some(path.into()), &env, app.clone())?;
    assert!(details[path].contains_key("Resource.Audit"));
    assert!(!details[path].contains_key("Resource.PowerManagement"));
    Ok(())
}

#[tokio::test]
async fn unreadable_folders_leave_out_only_the_paths_they_decide() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    std::fs::write(
        app.product_config().config_dir().join("folders.cfg"),
        "folder: west/child\n",
    )?;
    let ops = projection("ops@pdm", app)?;
    assert_eq!(ops.unavailable, [PlacementSource::Folders]);
    assert_ne!(ops.effective(&["system"]), 0);
    assert_eq!(ops.effective(&["resource/site-1/guest/211"]), 0);
    assert_eq!(ops.effective(&["folder/west"]), 0);
    assert!(audits_inventory(&projection("child@pdm", app)?));
    Ok(())
}

#[tokio::test]
async fn unreadable_remotes_leave_out_only_the_paths_they_decide() -> Result<(), Error> {
    let test = setup()?;
    let app = &test.app;
    let config = app.product_config().config_dir();
    std::fs::write(config.join("remotes.cfg"), "invalid")?;
    std::fs::write(config.join("folders.cfg"), "folder: west\n")?;
    let ops = projection("ops@pdm", app)?;
    assert_eq!(ops.unavailable, [PlacementSource::Remotes]);
    assert_ne!(ops.effective(&["folder/west"]), 0);
    assert_eq!(ops.any_below(&["resource"]), 0);
    Ok(())
}
