use anyhow::{Error, bail};
use http::{HeaderMap, Method, header::COOKIE};
use pdm_api_types::remotes::Remote;
use pdm_api_types::{Authid, PRIV_RESOURCE_AUDIT, PRIV_SYS_AUDIT, RealmRef};
use proxmox_access_control::{CachedUserInfo, acl};
use proxmox_auth_api::api::{ApiTicket, AuthContext, Authenticator, LockedTfaConfig};
use proxmox_auth_api::ticket::Ticket;
use proxmox_auth_api::{HMACKey, Keyring};
use proxmox_router::{Permission, check_api_permission};
use proxmox_section_config::typed::ApiSectionDataEntry;
use server::acl::{Access, PlacementPermissions};
use server::context::{ContextFactory, Home, PlacementError};

pub mod common;

struct TicketContext {
    keys: Keyring,
}

impl AuthContext for TicketContext {
    fn auth_prefix(&self) -> &'static str {
        "PDM"
    }
    fn auth_token_prefix(&self) -> &'static str {
        "PDMAPIToken"
    }
    fn auth_cookie_name(&self) -> &'static str {
        "PDMAuthCookie"
    }
    fn keyring(&self) -> &Keyring {
        &self.keys
    }
    fn csrf_secret(&self) -> &'static HMACKey {
        unreachable!()
    }
    fn lookup_realm(&self, _: &RealmRef) -> Option<Box<dyn Authenticator + Send + Sync>> {
        unreachable!()
    }
    fn auth_id_is_active(&self, auth: &Authid) -> Result<bool, Error> {
        Ok(CachedUserInfo::new()?.is_active_auth_id(auth))
    }
    fn tfa_config_write_lock(&self) -> Result<Box<dyn LockedTfaConfig>, Error> {
        unreachable!()
    }
    fn verify_token_secret(&self, _: &Authid, _: &str) -> Result<(), Error> {
        bail!("not a ticket")
    }
}

#[tokio::test]
async fn signed_ticket_and_local_privileges_do_not_require_inventory() -> Result<(), Error> {
    let test = common::exclusive_app(common::TestApplication::new);
    let app = &test.app;
    std::fs::write(
        app.product_config().config_dir().join("folders.cfg"),
        "not a section\n",
    )?;
    assert!(app.placement()?.folders().is_err());

    let (mut users, _) = proxmox_access_control::user::config()?;
    users.sections.insert(
        "reader@pdm".into(),
        ("user".into(), serde_json::json!({"userid":"reader@pdm"})),
    );
    proxmox_access_control::user::save_config(&users)?;
    acl::save_config(&acl::AclTree::from_raw("acl:1:/:reader@pdm:Auditor")?)?;
    let ctx = Box::leak(Box::new(TicketContext {
        keys: Keyring::generate_new_ec()?,
    }));
    proxmox_auth_api::set_auth_context(ctx);
    let ticket =
        Ticket::new("PDM", &ApiTicket::Full("reader@pdm".parse()?))?.sign(&ctx.keys, None)?;
    let mut headers = HeaderMap::new();
    headers.insert(COOKIE, format!("PDMAuthCookie={ticket}").parse()?);
    let (user, info) = server::auth::check_auth(&headers, &Method::GET)
        .await
        .map_err(|_| anyhow::anyhow!("valid ticket rejected"))?;
    assert_eq!(user, "reader@pdm");
    let allows = |permission: &Permission| {
        check_api_permission(permission, Some(&user), &Default::default(), &*info)
    };
    assert!(allows(&Permission::Privilege(
        &["system"],
        PRIV_SYS_AUDIT,
        false
    )));
    assert!(!allows(&Permission::Privilege(
        &["resource", "unknown"],
        PRIV_RESOURCE_AUDIT,
        false
    )));
    headers.insert(COOKIE, "PDMAuthCookie=invalid".parse()?);
    assert!(
        server::auth::check_auth(&headers, &Method::GET)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn snapshot_stays_consistent_after_acl_and_placement_changes() -> Result<(), Error> {
    let test = common::exclusive_app(common::TestApplication::new);
    let app = &test.app;
    let folders_path = app.product_config().config_dir().join("folders.cfg");
    std::fs::write(&folders_path, "folder: site\n")?;
    app.remote_config().write(Remote::parse_section_config(
        "test",
        "pve: pve\n\tauthid admin@test!pdm\n\tnodes 10.0.0.1\n\ttoken -\n",
    )?)?;
    common::set_acl("acl:1:/access/acl:reader@pdm:Auditor\nacl:1:/folder/site:reader@pdm:Auditor")?;
    let reader: Authid = "reader@pdm".parse()?;

    let before = Access::for_caller(reader.clone(), app)?;
    let acl_privs = before.privs(&["access", "acl"]);
    assert_ne!(acl_privs, 0);

    // Revoke the folder grant and file the remote into `site`. At no point did `reader@pdm` have
    // access to `pve`: the existing snapshot must keep its pre-change placement without returning
    // 503, and a fresh snapshot must see the revoked ACL.
    common::set_acl("acl:1:/access/acl:reader@pdm:Auditor")?;
    app.remote_config().write(Remote::parse_section_config(
        "test",
        "pve: pve\n\tauthid admin@test!pdm\n\tnodes 10.0.0.1\n\ttoken -\n\tfolder site\n",
    )?)?;
    // The first placement lookup on this snapshot must still see the original home.
    assert_eq!(before.placement()?.home("pve")?, Home::Unfiled);
    assert!(!before.may_audit(&["resource", "pve"]));
    assert_eq!(before.privs(&["access", "acl"]), acl_privs);

    let after = Access::for_caller(reader.clone(), app)?;
    assert_eq!(after.placement()?.home("pve")?, Home::Filed("site"));
    assert!(!after.may_audit(&["resource", "pve"]));

    // Re-granting the folder invalidates on ACL change and allows a fresh snapshot to audit `pve`.
    common::set_acl("acl:1:/folder/site:reader@pdm:Auditor")?;
    let granted = Access::for_caller(reader.clone(), app)?;
    assert!(granted.may_audit(&["resource", "pve"]));

    // Changing only remotes.cfg invalidates the cached snapshot and updates effective privileges.
    app.remote_config().write(Remote::parse_section_config(
        "test",
        "pve: pve\n\tauthid admin@test!pdm\n\tnodes 10.0.0.1\n\ttoken -\n",
    )?)?;
    assert!(!Access::for_caller(reader.clone(), app)?.may_audit(&["resource", "pve"]));

    // Filing `pve` back into `site` restores audit, then removing `site` from folders.cfg
    // invalidates on folder change alone.
    app.remote_config().write(Remote::parse_section_config(
        "test",
        "pve: pve\n\tauthid admin@test!pdm\n\tnodes 10.0.0.1\n\ttoken -\n\tfolder site\n",
    )?)?;
    assert!(Access::for_caller(reader.clone(), app)?.may_audit(&["resource", "pve"]));

    let tmp = folders_path.with_extension("new");
    std::fs::write(&tmp, "")?;
    std::fs::rename(&tmp, &folders_path)?;
    let unfoldered = Access::for_caller(reader, app)?;
    assert!(!unfoldered.may_audit(&["resource", "pve"]));
    Ok(())
}

#[tokio::test]
async fn permissions_follow_inventory_refresh_when_stamps_repeat() -> Result<(), Error> {
    let test = common::exclusive_app(common::TestApplication::new);
    let app = &test.app;
    let dir = app.product_config().config_dir();
    std::fs::write(dir.join("folders.cfg"), "folder: east\n\nfolder: west\n")?;
    let path = dir.join("remotes.cfg");
    let saved = dir.join("remotes.saved");
    let east = "pve: pve\n\tauthid admin@test!pdm\n\tnodes 10.0.0.1\n\ttoken -\n\tfolder east\n";
    std::fs::write(&path, east)?;
    let mtime = std::fs::metadata(&path)?.modified()?;
    common::set_acl("acl:1:/folder/east:reader@pdm:Auditor")?;
    let reader: Authid = "reader@pdm".parse()?;
    let before = Access::for_caller(reader.clone(), app)?;
    assert!(before.may_audit(&["resource", "pve"]));

    // The background inventory refresh reads placement without looking up permissions.
    std::fs::rename(&path, &saved)?;
    assert_eq!(app.placement()?.home("pve")?, Home::Unknown);

    // Reuse the saved inode to simulate two equal-size replacements in one timestamp tick
    // without depending on the filesystem's inode allocation policy.
    std::fs::write(&saved, east.replace("east", "west"))?;
    std::fs::File::options()
        .write(true)
        .open(&saved)?
        .set_modified(mtime)?;
    std::fs::rename(&saved, &path)?;
    let after = Access::for_caller(reader, app)?;
    assert_eq!(after.placement()?.home("pve")?, Home::Filed("west"));
    assert!(!after.may_audit(&["resource", "pve"]));
    assert!(before.may_audit(&["resource", "pve"]));
    Ok(())
}

#[tokio::test]
async fn placement_churn_still_allows_local_auth() -> Result<(), Error> {
    let _turn = common::exclusive_app(common::TestApplication::new);
    common::set_acl("acl:1:/access/acl:reader@pdm:Auditor")?;
    let mut factory = common::TestApplication::new();
    factory.after_remote_config_read = Some(|path| {
        // Replace the file on every attempt, before the cache can verify its stamp.
        proxmox_sys::fs::replace_file(path, b"", Default::default(), false).unwrap();
    });
    let app = factory.make_pdm_application()?;

    let perms = PlacementPermissions::new(&app)?;
    let reader: Authid = "reader@pdm".parse()?;
    assert_ne!(perms.lookup_privs(&reader, &["access", "acl"]), 0);
    assert_eq!(perms.placement().err(), Some(PlacementError::Changing));
    Ok(())
}

#[tokio::test]
async fn acl_cache_reloads_when_replaced_with_same_mtime() -> Result<(), Error> {
    let test = common::exclusive_app(common::TestApplication::new);
    let app = &test.app;
    let acl_path = common::test_setup().join("acl.cfg");
    let reader: Authid = "reader@pdm".parse()?;

    let grant_reader = "acl:1:/access/acl:reader@pdm:Auditor";
    let grant_other = "acl:1:/access/acl:other1@pdm:Auditor";
    assert_eq!(grant_reader.len(), grant_other.len());
    common::set_acl(grant_reader)?;
    let mtime = std::fs::metadata(&acl_path)?.modified()?;
    assert_ne!(
        Access::for_caller(reader.clone(), app)?.privs(&["access", "acl"]),
        0
    );

    // Replace acl.cfg while restoring the exact mtime, reproducing coarse filesystem timestamp
    // ticks where consecutive atomic replacements share the same (st_mtime, st_mtime_nsec).
    let set_acl_same_mtime = |raw: &str| -> Result<(), Error> {
        common::set_acl(raw)?;
        std::fs::File::options()
            .write(true)
            .open(&acl_path)?
            .set_modified(mtime)?;
        assert_eq!(std::fs::metadata(&acl_path)?.modified()?, mtime);
        Ok(())
    };

    // Equal-length replacement with the exact same mtime isolates the inode check from size.
    set_acl_same_mtime(grant_other)?;
    assert_eq!(
        Access::for_caller(reader.clone(), app)?.privs(&["access", "acl"]),
        0
    );

    set_acl_same_mtime("")?;
    assert_eq!(
        Access::for_caller(reader.clone(), app)?.privs(&["access", "acl"]),
        0
    );

    set_acl_same_mtime(grant_reader)?;
    assert_ne!(
        Access::for_caller(reader.clone(), app)?.privs(&["access", "acl"]),
        0
    );

    // Removing acl.cfg must also drop cached entries rather than serving the previous tree.
    std::fs::remove_file(&acl_path)?;
    assert_eq!(
        Access::for_caller(reader.clone(), app)?.privs(&["access", "acl"]),
        0
    );

    set_acl_same_mtime(grant_reader)?;
    assert_ne!(
        Access::for_caller(reader, app)?.privs(&["access", "acl"]),
        0
    );
    Ok(())
}
