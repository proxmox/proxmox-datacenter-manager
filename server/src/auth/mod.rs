//! Provides authentication primitives for the HTTP server

use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::OnceLock;

use anyhow::{Error, bail};

use const_format::concatcp;
use ldap::{AdAuthenticator, LdapAuthenticator};
use proxmox_access_control::CachedUserInfo;
use proxmox_auth_api::api::{Authenticator, LockedTfaConfig};
use proxmox_auth_api::ticket::Ticket;
use proxmox_auth_api::types::Authid;
use proxmox_auth_api::{HMACKey, Keyring};
use proxmox_ldap::types::{AdRealmConfig, LdapRealmConfig};
use proxmox_rest_server::AuthError;
use proxmox_router::{UserInformation, http_bail};
use proxmox_tfa::api::{OpenUserChallengeData, TfaConfig};

use pdm_api_types::{OpenIdRealmConfig, RealmRef, Userid, UsernameRef};

pub mod certs;
pub mod csrf;
pub mod key;
pub(crate) mod ldap;
pub mod tfa;

pub const TERM_PREFIX: &str = "PDMTERM";

/// Pre-load lazy-static pre-load things like csrf & auth key
pub fn init(use_private_key: bool) {
    crate::acl::init(pdm_buildcfg::configdir!("/access"))
        .expect("failed to setup access control config");

    let _ = key::public_auth_key(); // load with lazy_static
    let _ = csrf::csrf_secret(); // load with lazy_static
    setup_auth_context(use_private_key);
}

pub fn setup_keys() -> Result<(), Error> {
    if let Err(err) = key::generate_auth_key() {
        bail!("unable to generate auth key - {err}");
    }
    if let Err(err) = csrf::generate_csrf_key() {
        bail!("unable to generate csrf key - {err}");
    }
    if let Err(err) = certs::update_self_signed_cert(false) {
        bail!("unable to generate TLS certs - {err}");
    }
    Ok(())
}

pub async fn check_auth(
    headers: &http::HeaderMap,
    method: &hyper::Method,
) -> Result<(String, Box<dyn UserInformation + Sync + Send>), AuthError> {
    let name = proxmox_auth_api::api::http_check_auth(headers, method)?;
    Ok((
        name,
        Box::new(crate::acl::PlacementPermissions::new(
            &crate::context::pdm_application(),
        )?),
    ))
}

static AUTH_CONTEXT: OnceLock<PdmAuthContext> = OnceLock::new();

fn setup_auth_context(use_private_key: bool) {
    let keyring = if use_private_key {
        Keyring::with_private_key(key::private_auth_key().clone())
    } else {
        Keyring::with_public_key(key::public_auth_key().clone())
    };

    AUTH_CONTEXT
        .set(PdmAuthContext {
            keyring,
            csrf_secret: csrf::csrf_secret(),
        })
        .map_err(drop)
        .expect("auth context setup twice");

    proxmox_auth_api::set_auth_context(AUTH_CONTEXT.get().unwrap());
}

pub(crate) fn get_auth_context() -> Option<&'static PdmAuthContext> {
    AUTH_CONTEXT.get()
}

pub(crate) struct PdmAuthContext {
    keyring: Keyring,
    csrf_secret: &'static HMACKey,
}

impl proxmox_auth_api::api::AuthContext for PdmAuthContext {
    fn lookup_realm(&self, realm: &RealmRef) -> Option<Box<dyn Authenticator + Send + Sync>> {
        lookup_authenticator(realm).ok()
    }

    /// Get the current authentication keyring.
    fn keyring(&self) -> &Keyring {
        &self.keyring
    }

    /// The auth prefix without the separating colon. Eg. `"PDM"`.
    fn auth_prefix(&self) -> &'static str {
        "PDM"
    }

    /// API token prefix (without the `'='`).
    fn auth_token_prefix(&self) -> &'static str {
        "PDMAPIToken"
    }

    /// Auth cookie name.
    fn auth_cookie_name(&self) -> &'static str {
        "PDMAuthCookie"
    }

    /// Check if a userid is enabled and return a [`UserInformation`] handle.
    fn auth_id_is_active(&self, auth_id: &Authid) -> Result<bool, Error> {
        Ok(CachedUserInfo::new()?.is_active_auth_id(auth_id))
    }

    /// Access the TFA config with an exclusive lock.
    fn tfa_config_write_lock(&self) -> Result<Box<dyn LockedTfaConfig>, Error> {
        Ok(Box::new(PdmLockedTfaConfig {
            _lock: tfa::write_lock()?,
            config: tfa::read()?,
        }))
    }

    /// CSRF prevention token secret data.
    fn csrf_secret(&self) -> &'static HMACKey {
        self.csrf_secret
    }

    /// Verify a token secret.
    fn verify_token_secret(&self, token_id: &Authid, token_secret: &str) -> Result<(), Error> {
        proxmox_access_control::token_shadow::verify_secret(token_id, token_secret)
    }

    /// Check path based tickets. (Used for terminal tickets).
    fn check_path_ticket(
        &self,
        auth_id: &Authid,
        password: &str,
        path: String,
        privs: String,
        port: u16,
    ) -> Result<Option<bool>, Error> {
        if !password.starts_with(concatcp!(TERM_PREFIX, ":")) {
            return Ok(None);
        }

        if let Ok(proxmox_auth_api::ticket::Empty) = Ticket::parse(password).and_then(|ticket| {
            ticket.verify(
                &self.keyring,
                TERM_PREFIX,
                Some(&format!("{}{}{}", auth_id, path, port)),
            )
        }) {
            let access = crate::acl::Access::for_caller(
                auth_id.clone(),
                &crate::context::pdm_application(),
            )?;
            for (name, privilege) in pdm_api_types::PRIVILEGES {
                if *name == privs {
                    let mut path_vec = Vec::new();
                    for part in path.split('/') {
                        if !part.is_empty() {
                            path_vec.push(part);
                        }
                    }
                    access.check(&path_vec, *privilege)?;
                    return Ok(Some(true));
                }
            }
        }

        Ok(Some(false))
    }
}

pub(crate) fn lookup_authenticator(
    realm: &RealmRef,
) -> Result<Box<dyn Authenticator + Send + Sync>, Error> {
    match realm.as_str() {
        "pam" => Ok(Box::new(proxmox_auth_api::Pam::new(
            "proxmox-datacenter-auth",
        ))),
        "pdm" => Ok(Box::new(proxmox_auth_api::PasswordAuthenticator {
            config_filename: pdm_buildcfg::configdir!("/access/shadow.json"),
            lock_filename: pdm_buildcfg::configdir!("/access/shadow.json.lock"),
        })),
        realm => {
            let (domains, _digest) = pdm_config::domains::config()?;

            if let Ok(config) = domains.lookup::<LdapRealmConfig>("ldap", realm) {
                Ok(Box::new(LdapAuthenticator::new(config)))
            } else if let Ok(config) = domains.lookup::<AdRealmConfig>("ad", realm) {
                Ok(Box::new(AdAuthenticator::new(config)))
            } else if domains.lookup::<OpenIdRealmConfig>("openid", realm).is_ok() {
                Ok(Box::new(OpenIdAuthenticator()))
            } else {
                bail!("unknown realm {realm}");
            }
        }
    }
}

/// Authenticate users
pub(crate) fn authenticate_user<'a>(
    userid: &'a Userid,
    password: &'a str,
    client_ip: Option<&'a IpAddr>,
) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
    Box::pin(async move {
        lookup_authenticator(userid.realm())?
            .authenticate_user(userid.name(), password, client_ip)
            .await?;
        Ok(())
    })
}

struct PdmLockedTfaConfig {
    _lock: proxmox_product_config::ApiLockGuard,
    config: TfaConfig,
}

static USER_ACCESS: tfa::UserAccess = tfa::UserAccess;

impl LockedTfaConfig for PdmLockedTfaConfig {
    fn config_mut(&mut self) -> (&dyn OpenUserChallengeData, &mut TfaConfig) {
        (&USER_ACCESS, &mut self.config)
    }

    fn save_config(&mut self) -> Result<(), Error> {
        tfa::write(&self.config)
    }
}

struct OpenIdAuthenticator();
/// When a user is manually added, the lookup_authenticator is called to verify that
/// the realm exists. Thus, it is necessary to have an (empty) implementation for
/// OpenID as well.
impl Authenticator for OpenIdAuthenticator {
    fn authenticate_user<'a>(
        &'a self,
        _username: &'a UsernameRef,
        _password: &'a str,
        _client_ip: Option<&'a IpAddr>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async move {
            http_bail!(
                NOT_IMPLEMENTED,
                "password authentication is not implemented for OpenID realms"
            );
        })
    }

    fn store_password(
        &self,
        _username: &UsernameRef,
        _password: &str,
        _client_ip: Option<&IpAddr>,
    ) -> Result<(), Error> {
        http_bail!(
            NOT_IMPLEMENTED,
            "storing passwords is not implemented for OpenID realms"
        );
    }

    fn remove_password(&self, _username: &UsernameRef) -> Result<(), Error> {
        http_bail!(
            NOT_IMPLEMENTED,
            "storing passwords is not implemented for OpenID realms"
        );
    }
}
