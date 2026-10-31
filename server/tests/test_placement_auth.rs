use anyhow::{Error, bail};
use http::{HeaderMap, Method, header::COOKIE};
use pdm_api_types::{Authid, PRIV_RESOURCE_AUDIT, PRIV_SYS_AUDIT, RealmRef};
use proxmox_access_control::{CachedUserInfo, acl};
use proxmox_auth_api::api::{ApiTicket, AuthContext, Authenticator, LockedTfaConfig};
use proxmox_auth_api::ticket::Ticket;
use proxmox_auth_api::{HMACKey, Keyring};
use proxmox_router::{Permission, check_api_permission};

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
    common::test_setup();
    let factory = common::TestApplication::new();
    let app = server::context::init_with_factory(&factory)?;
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
