use pdm_api_types::folders::FolderEntry;
use pdm_api_types::remotes::Remote;
use pdm_api_types::{
    ConfigDigest, PRIV_RESOURCE_AUDIT as AUDIT, PRIV_RESOURCE_POWER_MANAGEMENT as POWER,
    ROLE_ADMINISTRATOR, ROLE_RESOURCE_OPERATOR as OPERATOR,
};
use pdm_config::folders::FolderTree;
use proxmox_section_config::typed::ApiSectionDataEntry;

use super::*;

fn index(folders: Result<&str, &str>) -> PlacementIndex {
    let remotes = [
        ("site-1", "\n    folder eu/at/vienna"),
        ("site-10", "\n    folder west"),
        ("unfiled", ""),
        ("dangling", "\n    folder gone"),
    ]
    .map(|(id, home)| {
        format!("pve: {id}\n    authid root@pam!api\n    nodes localhost\n    token -{home}\n")
    })
    .join("\n");
    let remotes = Remote::parse_section_config("test", &remotes).unwrap();
    let folders = folders
        .map(|text| {
            let entries = FolderEntry::parse_section_config("test", text).unwrap();
            (
                FolderTree::try_from(entries).unwrap(),
                ConfigDigest::from_slice(text),
            )
        })
        .map_err(|err| anyhow::format_err!("{err}"));
    PlacementIndex::new(Ok((remotes, ConfigDigest::from_slice([]))), folders)
}

/// The placement of a snapshot that read `index` already.
fn loaded(index: PlacementIndex) -> Placement {
    struct Defaults;
    impl crate::context::ContextFactory for Defaults {}
    use crate::context::ContextFactory as _;

    let app = Defaults.make_pdm_application().unwrap();
    Placement::Cached(app, OnceLock::from(Ok(Arc::new(index))))
}

const TREE: &str =
    "folder: eu\n\nfolder: eu/at\n\nfolder: eu/at/vienna\n\nfolder: west\n\nfolder: west/at\n";

fn permissions(raw: &str) -> PlacementPermissions {
    let _ = proxmox_access_control::init::init_access_config(&AccessControlConfig);
    PlacementPermissions {
        acl: Arc::new(AclTree::from_raw(raw).unwrap()),
        placement: loaded(index(Ok(TREE))),
    }
}

#[test]
fn folder_grants_cross_only_their_own_subtree() {
    let info = permissions(
        "acl:1:/folder:operator@pdm:Administrator\n\
         acl:1:/folder/eu:operator@pdm:ResourceOperator",
    );
    let user = "operator@pdm".parse().unwrap();
    for path in ["eu", "eu/at", "eu/at/vienna"] {
        assert_eq!(info.lookup_privs(&user, &["folder", path]), OPERATOR);
    }
    assert_eq!(
        info.lookup_privs(&user, &["resource/site-1", "guest/101"]),
        OPERATOR
    );
    for id in ["site-10", "unfiled", "dangling", "unknown"] {
        assert_eq!(info.lookup_privs(&user, &["resource", id]), 0, "{id}");
    }
    for path in ["west", "west/at", "at", "eu/missing", "missing"] {
        assert_eq!(info.lookup_privs(&user, &["folder", path]), 0, "{path}");
    }
}

#[test]
fn resource_entries_reach_every_folder() {
    let info = permissions(
        "acl:1:/resource:fleet@pdm:ResourceAuditor\n\
         acl:1:/:denied@pdm:ResourceOperator\n\
         acl:1:/resource:denied@pdm:NoAccess\n\
         acl:1:/folder/eu/at:denied@pdm:ResourceAuditor",
    );
    let fleet = "fleet@pdm".parse().unwrap();
    let denied = "denied@pdm".parse().unwrap();
    for (path, below_denial) in [
        ("eu", 0),
        ("eu/at", AUDIT),
        ("eu/at/vienna", AUDIT),
        ("west", 0),
        ("west/at", 0),
    ] {
        assert_eq!(
            info.lookup_privs(&fleet, &["folder", path]),
            AUDIT,
            "{path}"
        );
        assert_eq!(
            info.lookup_privs(&denied, &["folder", path]),
            below_denial,
            "{path}"
        );
    }
}

#[test]
fn the_walk_follows_the_acl_nodes_along_the_folder_path() {
    let info = permissions(
        "acl:1:/folder/eu:user@pdm:ResourceOperator\n\
         acl:0:/folder/eu/at:user@pdm:NoAccess\n\
         acl:1:/folder/eu/at:other@pdm:ResourceAuditor\n\
         acl:1:/folder/eu/at/vienna:other@pdm:NoAccess",
    );
    let user = "user@pdm".parse().unwrap();
    let other = "other@pdm".parse().unwrap();
    let privs = |auth, path: &str| info.lookup_privs(auth, &[path]);
    assert_eq!(privs(&user, "folder/eu/at"), 0);
    assert_eq!(privs(&user, "folder/eu/at/vienna"), OPERATOR);
    assert_eq!(privs(&user, "resource/site-1/guest/100"), OPERATOR);
    assert_eq!(privs(&other, "folder/eu/at"), AUDIT);
    assert_eq!(privs(&other, "folder/west/at"), 0);
    assert_eq!(privs(&other, "folder/eu/at/vienna"), 0);
    assert_eq!(privs(&other, "resource/site-1"), 0);
    assert_eq!(info.child_privs(&user, &["folder/eu"]), 0);
    for (path, below) in [
        ("folder", true),
        ("folder/eu", true),
        ("folder/eu/at", false),
    ] {
        assert_eq!(
            info.any_privs_below(&other, &[path], AUDIT).unwrap(),
            below,
            "{path}"
        );
    }
}

#[test]
fn exact_denial_does_not_replace_the_child_default() {
    let info = permissions(
        "acl:1:/resource:user@pdm:ResourceOperator\n\
         acl:1:/folder/eu/at:user@pdm:ResourceAuditor\n\
         acl:0:/resource/site-1:user@pdm:NoAccess\n\
         acl:1:/resource/site-1/guest/100:user@pdm:ResourceOperator",
    );
    let user = "user@pdm".parse().unwrap();
    assert_eq!(
        info.lookup_privs_details(&user, &["resource", "site-1"]),
        (0, 0)
    );
    assert_eq!(info.child_privs(&user, &["resource", "site-1"]), AUDIT);
    assert_eq!(
        info.lookup_privs(&user, &["resource/site-1/node/n1/system"]),
        AUDIT
    );
    assert_eq!(
        info.lookup_privs(&user, &["resource/site-1/guest/100"]),
        OPERATOR
    );
    assert!(
        info.any_privs_below(&user, &["resource/site-1"], POWER)
            .unwrap()
    );
}

#[test]
fn fleet_admission_uses_real_remote_and_owner_change_points() {
    let info = permissions(
        "acl:1:/resource:user@pdm!key:ResourceOperator\n\
         acl:1:/resource/site-1/guest/100:user@pdm:ResourceAuditor\n\
         acl:1:/resource:denied@pdm:ResourceOperator\n\
         acl:1:/folder/eu:denied@pdm:NoAccess\n\
         acl:1:/folder/west:denied@pdm:NoAccess\n\
         acl:1:/resource/unfiled:denied@pdm:NoAccess",
    );
    let token = "user@pdm!key".parse().unwrap();
    assert_eq!(info.lookup_privs(&token, &["resource/site-1"]), 0);
    assert!(info.any_privs_below(&token, &["resource"], AUDIT).unwrap());
    assert!(!info.any_privs_below(&token, &["resource"], POWER).unwrap());
    let denied = "denied@pdm".parse().unwrap();
    assert_eq!(info.lookup_privs(&denied, &["resource"]), OPERATOR);
    assert!(!info.any_privs_below(&denied, &["resource"], AUDIT).unwrap());
}

#[test]
#[allow(clippy::disallowed_methods)]
fn unfiled_remote_matches_ordinary_access_control() {
    let info = permissions(
        "acl:1:/:user@pdm:ResourceAuditor\n\
         acl:0:/resource/unfiled/guest:user@pdm:ResourceOperator\n\
         acl:1:/resource/unfiled/guest/100:user@pdm:NoAccess",
    );
    let user = "user@pdm".parse().unwrap();
    for suffix in [
        "unfiled",
        "unfiled/guest",
        "unfiled/guest/100",
        "unfiled/guest/101",
        "unfiled/node/n1",
    ] {
        let path = ["resource", suffix];
        assert_eq!(
            info.lookup_privs_details(&user, &path),
            info.acl.lookup_privs_details(&user, &path)
        );
    }
}

#[test]
fn owner_and_token_limits_follow_the_same_folder_walk() {
    let info = permissions(
        "acl:1:/folder/eu:user@pdm,user@pdm!key,root@pam!key:ResourceOperator\n\
         acl:1:/resource/site-1/guest/100:user@pdm:NoAccess\n\
         acl:1:/resource/site-1/guest/101:user@pdm!key:ResourceAuditor",
    );
    let token = "user@pdm!key".parse().unwrap();
    for (id, mask) in [("100", 0), ("101", AUDIT), ("102", OPERATOR)] {
        assert_eq!(
            info.lookup_privs(&token, &["resource/site-1/guest", id]),
            mask
        );
    }
    let root_token = "root@pam!key".parse().unwrap();
    assert_eq!(
        info.lookup_privs(&root_token, &["resource/site-1/guest/100"]),
        OPERATOR
    );
    assert_eq!(info.lookup_privs(&root_token, &["resource/site-10"]), 0);
}

#[test]
fn broken_placement_does_not_expand_fleet_or_root_token_grants() {
    let mut info = permissions("acl:1:/:user@pdm,root@pam!key:ResourceOperator");
    let user = "user@pdm".parse().unwrap();
    info.placement = loaded(index(Err("invalid folders.cfg")));
    assert_eq!(info.lookup_privs(&user, &["resource/unfiled"]), OPERATOR);
    assert_eq!(info.lookup_privs(&user, &["resource/site-1"]), 0);
    assert_eq!(
        info.lookup_privs(&"root@pam!key".parse().unwrap(), &["resource/site-1"]),
        0
    );
    assert_eq!(
        info.lookup_privs(&"root@pam".parse().unwrap(), &["resource/site-1"]),
        ROLE_ADMINISTRATOR
    );
    assert!(
        info.any_privs_below(&user, &["resource/site-1"], AUDIT)
            .is_err()
    );
    assert_eq!(
        info.check_privs(&user, &["resource/site-1"], AUDIT, false)
            .unwrap_err()
            .downcast::<proxmox_router::HttpError>()
            .unwrap()
            .code,
        http::StatusCode::FORBIDDEN
    );
}

#[test]
fn ordinary_namespaces_do_not_load_placement() {
    struct Defaults;
    impl crate::context::ContextFactory for Defaults {}
    use crate::context::ContextFactory as _;

    let mut info = permissions("acl:1:/:user@pdm:ResourceOperator");
    info.placement = Placement::Cached(Defaults.make_pdm_application().unwrap(), OnceLock::new());
    let user = "user@pdm".parse().unwrap();
    for path in ["system/status", "access/acl", "view/site", "resource", "/"] {
        assert_eq!(info.lookup_privs(&user, &[path]), OPERATOR);
    }
    let Placement::Cached(_, index) = &info.placement;
    assert!(index.get().is_none());
}
