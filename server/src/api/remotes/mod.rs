//! Manage remote configuration.

use std::collections::HashSet;
use std::future::Future;

use anyhow::{Error, bail, format_err};
use pdm_config::remotes::RemoteConfig;

use crate::acl::{Access, LockedPlacement, ReadScope, auth_id};
use crate::context::PdmApplication;
use proxmox_product_config::ApiLockGuard;
use proxmox_router::{
    HttpError, Permission, Router, RpcEnvironment, SubdirMap, http_bail, http_err,
    list_subdirs_api_method,
};
use proxmox_rrd_api_types::RrdMode;
use proxmox_rrd_api_types::RrdTimeframe;
use proxmox_schema::{api, param_bail};
use proxmox_section_config::typed::SectionConfigData;
use proxmox_sortable_macro::sortable;
use proxmox_time::{epoch_i64, epoch_to_rfc2822};

use pbs_api_types::{Tokenname, Userid};
use pdm_api_types::folders::FOLDER_PATH_SCHEMA;
use pdm_api_types::remotes::{
    CREATE_TOKEN_SCHEMA, DeletableRemoteProperty, ListedRemote, REMOTE_ID_SCHEMA, Remote,
    RemoteType, RemoteUpdater, TlsProbeOutcome,
};
use pdm_api_types::rrddata::RemoteDatapoint;
use pdm_api_types::{
    Authid, ConfigDigest, HOST_OPTIONAL_PORT_FORMAT, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY,
};
use pve_api_types::ClusterOptionsTokenPolicy;

use crate::metric_collection::trigger_remote_metric_collection;
use crate::remote_cache::RemoteMappingCache;
use crate::{connection, pbs_client, remote_error};

use super::pve;
use super::rrd_common;
use super::rrd_common::DataPoint;

pub(crate) mod metric_collection;
pub(crate) mod shell;
mod status;
pub(crate) mod tasks;
pub(crate) mod updates;

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    ("remote", &REMOTE_ROUTER),
    (
        "status",
        &Router::new().get(&status::API_METHOD_GET_REMOTE_STATUS)
    ),
    ("updates", &updates::ROUTER),
    ("tasks", &tasks::ROUTER),
    ("metric-collection", &metric_collection::ROUTER),
]);

pub const REMOTE_ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_REMOTES)
    .post(&API_METHOD_ADD_REMOTE)
    .match_all("id", &ITEM_ROUTER);

const ITEM_ROUTER: Router = Router::new()
    .put(&API_METHOD_UPDATE_REMOTE)
    .delete(&API_METHOD_REMOVE_REMOTE)
    .get(&list_subdirs_api_method!(REMOTE_SUBDIRS))
    .subdirs(REMOTE_SUBDIRS);

#[sortable]
const REMOTE_SUBDIRS: SubdirMap = &sorted!([
    ("config", &Router::new().get(&API_METHOD_REMOTE_CONFIG)),
    (
        "package-versions",
        &Router::new().get(&updates::API_METHOD_GET_PACKAGE_VERSIONS)
    ),
    ("version", &Router::new().get(&API_METHOD_VERSION)),
    (
        "probe-certificate",
        &Router::new().post(&API_METHOD_PROBE_REMOTE_CERTIFICATE)
    ),
    (
        "rrddata",
        &Router::new().get(&API_METHOD_GET_PER_REMOTE_RRD_DATA)
    ),
]);

pub fn get_remote<'a>(
    config: &'a SectionConfigData<Remote>,
    id: &str,
) -> Result<&'a Remote, Error> {
    config
        .get(id)
        .ok_or_else(|| http_err!(NOT_FOUND, "no such remote '{id}'"))
}

/// Look up a remote for an API call on one of its nodes, refusing aliases of a node.
///
/// The privileges of such calls are checked on an ACL path with the node name, which must be the
/// node the call acts on. The single node of a PBS remote is called "localhost", and the remote
/// ignores the name, so any other name would reach the same node. A PVE remote runs a call for
/// "localhost" on whichever node received it.
pub fn get_remote_for_node<'a>(
    config: &'a SectionConfigData<Remote>,
    id: &str,
    node: &str,
) -> Result<&'a Remote, Error> {
    let remote = get_remote(config, id)?;
    let alias = match remote.ty {
        RemoteType::Pbs => node != "localhost",
        RemoteType::Pve => node == "localhost",
    };
    if alias {
        http_bail!(NOT_FOUND, "no such node '{node}'");
    }
    Ok(remote)
}

/// Reauthorize `caller` from a fresh snapshot before acting on what a call learned from `original`.
/// A move alone need not invalidate it, but a different remote must never receive the resulting
/// operation.
///
/// A caller holding the remote configuration `lock` pairs the result with secrets read under it,
/// so its snapshot is read from the files, not from the shared cache.
pub(crate) fn recheck_dispatch<T>(
    original: &Remote,
    caller: &Authid,
    lock: Option<&ApiLockGuard>,
    authorize: impl FnOnce(&Access) -> Result<T, Error>,
) -> Result<(Access, T), Error> {
    let app = crate::context::pdm_application();
    let access = match lock {
        Some(_) => Access::loaded(caller.clone(), &app)?,
        None => Access::for_caller(caller.clone(), &app)?,
    };
    let checked = authorize(&access)?;
    let current = get_remote(access.remotes()?, &original.id)?;
    connection::check_dispatch_target(original, current)?;
    Ok((access, checked))
}

/// Builder for iterating over remotes with optional filtering.
///
/// Loads the remote config once, skips disabled remotes and provides chainable filter methods.
/// Implements [`IntoIterator`] so it can be used directly in `for`
/// loops or passed to iterator adapters.
///
/// # Examples
///
/// Filter by remote type:
/// ```
/// use pdm_api_types::remotes::{Remote, RemoteType};
/// use proxmox_section_config::typed::ApiSectionDataEntry;
/// use server::api::remotes::RemoteIterator;
///
/// let config = Remote::parse_section_config("test", "\
/// pve: my-pve
/// \tauthid admin@test!token
/// \tnodes 10.0.0.1
/// \ttoken secret
///
/// pbs: my-pbs
/// \tauthid admin@test!token
/// \tnodes 10.0.0.2
/// \ttoken secret
/// ").unwrap();
///
/// let names: Vec<String> = RemoteIterator::from_config(config)
///     .remote_type(RemoteType::Pve)
///     .into_names()
///     .collect();
/// assert_eq!(names, ["my-pve"]);
/// ```
///
/// With privilege filtering (requires initialized auth subsystem):
/// ```ignore
/// let remotes = RemoteIterator::new(app.remote_config())?
///     .remote_type(RemoteType::Pve)
///     .any_privs(&access, PRIV_RESOURCE_AUDIT)
///     .into_remotes();
/// fetcher.do_for_all_remotes(remotes, ...).await;
/// ```
pub struct RemoteIterator {
    remotes: Vec<(String, Remote)>,
}

impl RemoteIterator {
    /// Load the remote config and iterate over enabled remotes.
    pub fn new(config_impl: &dyn RemoteConfig) -> Result<Self, Error> {
        let (config, _) = config_impl.read()?;
        Ok(Self::from_config(config))
    }

    /// Iterate over enabled remotes in an existing [`SectionConfigData`].
    pub fn from_config(config: SectionConfigData<Remote>) -> Self {
        Self {
            remotes: config
                .into_iter()
                .filter(|(_, remote)| !remote.is_disabled())
                .collect(),
        }
    }

    pub(crate) fn from_placement(index: &crate::context::PlacementIndex) -> Result<Self, Error> {
        Ok(Self::from_config(index.remotes()?.0.clone()))
    }

    /// Keep only remotes of the given type.
    pub fn remote_type(mut self, ty: RemoteType) -> Self {
        self.remotes.retain(|(_, r)| r.ty == ty);
        self
    }

    /// Keep only remotes where the user has *any* of the given privileges on `/resource/{remote}`.
    ///
    /// When multiple privilege bits are OR'd together, a remote is kept if
    /// the user has **at least one** of them.
    pub fn any_privs(mut self, access: &Access, privs: u64) -> Self {
        self.remotes
            .retain(|(name, _)| access.privs(&["resource", name]) & privs != 0);
        self
    }

    /// Keep only remotes where the user has *all* of the given privileges on `/resource/{remote}`.
    ///
    /// When multiple privilege bits are OR'd together, a remote is kept
    /// only if the user has **every one** of them.
    pub fn all_privs(mut self, access: &Access, privs: u64) -> Self {
        self.remotes
            .retain(|(name, _)| access.privs(&["resource", name]) & privs == privs);
        self
    }

    /// Keep only remotes whose id is in the given set.
    pub fn name_filter<T: std::borrow::Borrow<str> + Eq + std::hash::Hash>(
        mut self,
        names: &HashSet<T>,
    ) -> Self {
        self.remotes.retain(|(_, r)| names.contains(r.id.as_str()));
        self
    }

    /// Consume the builder and return an iterator of just the [`Remote`] values (dropping the
    /// names).
    ///
    /// Useful when passing to [`ParallelFetcher::do_for_all_remotes`].
    pub fn into_remotes(self) -> impl Iterator<Item = Remote> {
        self.remotes.into_iter().map(|(_, r)| r)
    }

    /// Consume the builder and return an iterator of just the remote names.
    pub fn into_names(self) -> impl Iterator<Item = String> {
        self.remotes.into_iter().map(|(name, _)| name)
    }
}

fn remotes_to_refresh(access: &Access) -> Result<Vec<Remote>, Error> {
    let config = access.remotes()?;
    if config.is_empty() {
        access.check(&["resource"], PRIV_RESOURCE_MODIFY)?;
        http_bail!(BAD_REQUEST, "no remotes configured");
    }

    // A refresh queries a remote as a whole, so a privilege below it is not enough.
    let mut remotes: Vec<_> = config
        .into_iter()
        .filter(|(id, _)| access.privs(&["resource", id]) & PRIV_RESOURCE_MODIFY != 0)
        .map(|(_, remote)| remote.clone())
        .collect();
    if remotes.is_empty() {
        http_bail!(FORBIDDEN, "no remote that the user may refresh");
    }

    remotes.retain(|remote| !remote.is_disabled());
    if remotes.is_empty() {
        http_bail!(BAD_REQUEST, "no enabled remotes available to refresh");
    }
    Ok(remotes)
}

/// Consuming iteration yields `(String, Remote)` pairs.
impl IntoIterator for RemoteIterator {
    type Item = (String, Remote);
    type IntoIter = std::vec::IntoIter<(String, Remote)>;

    fn into_iter(self) -> Self::IntoIter {
        self.remotes.into_iter()
    }
}

#[api(
    input: {
        properties: {
            folder: {
                schema: FOLDER_PATH_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Only remotes on which the user has `Resource.Audit` are listed.",
    },
    returns: {
        description: "The list of configured remotes.",
        type: Array,
        items: {
            type: ListedRemote,
        },
    },
)]
/// List all the remotes this instance is managing.
pub fn list_remotes(
    folder: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<ListedRemote>, Error> {
    let scope = ReadScope::resolve(rpcenv, &app, None, folder.as_deref())?;
    let (remotes, digest) = scope.access().remote_config()?;
    rpcenv["digest"] = digest.to_hex().into();

    let cache = RemoteMappingCache::get();
    Ok(remotes
        .into_iter()
        .filter(|(name, _)| scope.lists_remote(name))
        .map(|(_, remote)| ListedRemote {
            cluster: match remote.ty {
                RemoteType::Pve => cache.is_cluster(&remote.id),
                RemoteType::Pbs => Some(false),
            },
            remote: visible_config(remote, scope.access()),
        })
        .collect())
}

// FIXME: need to have a type spanning all remote types here... SOMEHOW... (eg. oneOf support)
#[api(
    input: {
        properties: {
            entry: {
                flatten: true,
                type: Remote,
            },
            "create-token": {
                optional: true,
                schema: CREATE_TOKEN_SCHEMA,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Add a new remote to manage.
///
/// If `create-token` is specified, a new API token is generated on the target
/// remote with the given name and used instead of the existing authentication
/// details in the entry. Otherwise, the entry must contain an API token.
///
/// Creating the token times out after 180 seconds. Waiting for the configuration lock and saving
/// the new entry do not count toward this limit.
pub async fn add_remote(
    mut entry: Remote,
    create_token: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    if create_token.is_none() && !entry.authid.is_token() {
        param_bail!(
            "authid",
            "'{}' is not an API token, set 'create-token' to create one",
            entry.authid
        );
    }

    // Token creation is a network round trip, so keep the global config lock out of that window
    // and only serialize mutations of this one remote for its duration.
    let _remote_lock = lock_remote_async(&entry.id).await?;

    let caller = auth_id(rpcenv)?;
    let created_token = match create_token {
        Some(token_name) => {
            drop(lock_new_remote(&app, &entry, &caller)?);
            let endpoint = entry
                .nodes
                .first()
                .map(|node| node.hostname.clone())
                .unwrap_or_default();
            create_token_with_timeout(&endpoint, create_remote_token(&mut entry, token_name))
                .await?;
            true
        }
        None => false,
    };

    let name = entry.id.clone();
    let enabled = !entry.is_disabled();
    let detect_ceph = enabled && entry.ty == RemoteType::Pve;

    if let Err(err) = insert_remote(&app, &entry, &caller) {
        // The per-remote lock excludes concurrent adds, so only an out-of-band edit or a failed
        // save gets here, but the token created for this attempt must not be orphaned either way.
        if created_token {
            // A token created during onboarding needs cleanup even if the remote starts disabled.
            let rollback = Remote {
                disable: None,
                ..entry
            };
            if let Err(cleanup_err) = delete_remote_token(&rollback).await {
                return Err(format_err!(
                    "{err} - deleting the new token could not be confirmed ({cleanup_err}), check \
                     whether the token exists on the remote before retrying"
                ));
            }
        }
        return Err(err);
    }

    if enabled {
        if let Err(e) = trigger_remote_metric_collection(vec![name.clone()], false).await {
            log::error!("could not trigger metric collection after adding remote: {e}");
        }
    }

    // Detect a new remote's Ceph cluster without waiting for the periodic sweep.
    if detect_ceph {
        tokio::spawn(async move {
            if let Err(e) = crate::ceph::sweep::detect_and_upsert(std::slice::from_ref(&name)).await
            {
                log::error!("ceph auto-detection after adding remote {name} failed: {e}");
            }
        });
    }

    Ok(())
}

/// Lock mutations of one remote on a blocking thread. Another mutation can hold the lock while it
/// waits for the remote, and waiting for the lock must not stall a thread of the async runtime.
async fn lock_remote_async(id: &str) -> Result<ApiLockGuard, Error> {
    let id = id.to_string();
    tokio::task::spawn_blocking(move || pdm_config::remotes::lock_remote(&id)).await?
}

fn lock_new_remote(
    app: &PdmApplication,
    entry: &Remote,
    caller: &Authid,
) -> Result<LockedPlacement, Error> {
    let locked = LockedPlacement::with_remotes(app, caller.clone())?;
    locked.check(&["resource"], PRIV_RESOURCE_MODIFY)?;
    if entry.folder.is_some() {
        locked.check_home_change(entry.folder.as_deref())?;
    }
    if locked.remotes()?.contains_key(&entry.id) {
        bail!("entry {:?} already exists", entry.id);
    }
    Ok(locked)
}

fn insert_remote(app: &PdmApplication, entry: &Remote, caller: &Authid) -> Result<(), Error> {
    let locked = lock_new_remote(app, entry, caller)?;
    let mut remotes = locked.remotes()?.clone();
    remotes.insert(entry.id.clone(), entry.clone());
    pdm_config::remotes::save_config(remotes)?;
    if let Some(folder) = &entry.folder {
        log::info!("{caller} filed new remote '{}' in '{folder}'", entry.id);
    }
    Ok(())
}

/// Token creation gets the onboarding deadline too. It cannot be retried blindly, so an expired
/// deadline is reported as an uncertain outcome.
async fn create_token_with_timeout<T>(
    endpoint: &str,
    future: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    match tokio::time::timeout(connection::ONBOARDING_TIMEOUT, future).await {
        Ok(result) => result.map_err(|err| {
            let endpoint = crate::remote_error::Endpoint::new(
                endpoint,
                crate::remote_error::Fingerprint::Unknown,
            );
            connection::onboarding_http_error(&endpoint, err)
        }),
        Err(_) => {
            let secs = connection::ONBOARDING_TIMEOUT.as_secs();
            http_bail!(
                GATEWAY_TIMEOUT,
                "creating the API token on '{endpoint}' timed out after {secs} seconds - check whether the token exists on the remote before retrying"
            )
        }
    }
}

/// Shorten the `Client` error message and warn when a token may have been left behind.
///
/// Only a connection failure proves that the request never reached the remote. 401 and 403 count as
/// refusals, since stock PVE and PBS check permissions before creating the token. Any other error
/// can occur after the token was stored, for example a plain 400 from the proxy when the privileged
/// daemon fails after saving it, so the message warns against a blind retry.
fn short_create_err(err: proxmox_client::Error) -> Error {
    use http::StatusCode;

    let detail = remote_error::describe(&err);
    let message = match &err {
        proxmox_client::Error::Connect(_) => format!("error creating token: {detail}"),
        proxmox_client::Error::Unauthorized
        | proxmox_client::Error::Api(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) => {
            format!("error creating token: {detail}")
        }
        _ => format!(
            "error creating token: {detail} - check whether the token exists on the remote before \
             retrying"
        ),
    };
    token_error(&err, message)
}

/// The error of a failed request for the token of a remote that is being added, described in
/// `message`, with the status of other failed requests while adding a remote.
fn token_error(err: &proxmox_client::Error, message: String) -> Error {
    let status = connection::onboarding_status(remote_error::classify(err));
    HttpError::new(status, message).into()
}

/// The remote answered with a token ID PDM cannot use, so the token exists but cannot be adopted.
fn unusable_token_id_err(err: impl std::fmt::Display, cleaned_up: bool) -> Error {
    if cleaned_up {
        format_err!(
            "error creating token: the remote returned an unusable token ID ({err}), the new \
             token was deleted"
        )
    } else {
        format_err!(
            "error creating token: the remote returned an unusable token ID ({err}), and deleting \
             the new token could not be confirmed - check whether the token exists on the remote \
             before retrying"
        )
    }
}

/// Granting privileges to a new token failed, so it got deleted again, or may remain without any.
fn token_acl_err(err: proxmox_client::Error, cleaned_up: bool) -> Error {
    let detail = remote_error::describe(&err);
    let message = if cleaned_up {
        format!(
            "error creating token: the token policy of the remote requires privilege separation, \
             but granting privileges to the new token failed ({detail}), the new token was deleted"
        )
    } else {
        format!(
            "error creating token: the token policy of the remote requires privilege separation, \
             but granting privileges to the new token failed ({detail}), and deleting the new \
             token could not be confirmed - check whether the token exists on the remote before \
             retrying"
        )
    };
    token_error(&err, message)
}

/// Create an API token on the remote and switch the entry's authentication to it.
async fn create_remote_token(entry: &mut Remote, token_name: String) -> Result<(), Error> {
    let nodename = proxmox_sys::nodename();
    let date = epoch_to_rfc2822(epoch_i64())?;
    let comment = Some(format!("auto-generated by PDM host '{nodename}' on {date}"));

    let (authid, token) = match entry.ty {
        RemoteType::Pve => {
            let client = pve::connect_or_login(entry).await?;
            create_pve_token(&*client, entry.authid.user(), &token_name, comment).await?
        }
        RemoteType::Pbs => {
            let client = pbs_client::connect_or_login(entry).await?;
            let tokenname = Tokenname::try_from(token_name)?;
            create_pbs_token(&client, entry.authid.user(), &tokenname, comment).await?
        }
    };
    entry.authid = authid;
    entry.token = token;
    Ok(())
}

/// Read the token policy of a Proxmox VE remote.
///
/// Remotes without token policy support give none, like older ones that only return it with
/// `Sys.Audit` on `/`. The token is then created as before, and a policy that the remote enforces
/// after all rejects it with its own error.
async fn pve_token_policy(client: &connection::PveClient) -> Option<ClusterOptionsTokenPolicy> {
    match client.cluster_options().await {
        Ok(options) => options.token_policy,
        Err(err) => {
            log::warn!(
                "could not read the token policy of the remote, assuming none: {}",
                remote_error::describe(&err)
            );
            None
        }
    }
}

/// The expiration date to request for a new token on a Proxmox VE remote, `None` for none.
///
/// Tokens do not get renewed, so only request one if the token policy of the remote requires it,
/// and then the maximum lifetime. That counts from the clock of the remote, as the remote checks
/// the date against it. A policy that gives tokens the maximum lifetime by itself gets no date.
async fn pve_token_expire(
    client: &connection::PveClient,
    policy: Option<&ClusterOptionsTokenPolicy>,
) -> Result<Option<u64>, Error> {
    let Some(policy) = policy else {
        return Ok(None);
    };
    match policy.max_lifetime {
        Some(_) if policy.default_to_max_lifetime.unwrap_or_default() => Ok(None),
        Some(max_lifetime) => {
            let now = client
                .node_time("localhost")
                .await
                .map_err(|err| {
                    let message = format!(
                        "error reading the time of the remote: {}",
                        remote_error::describe(&err)
                    );
                    token_error(&err, message)
                })?
                .time;
            Ok(Some(now.saturating_add(max_lifetime)))
        }
        None if policy.require_expiry.unwrap_or_default() => bail!(
            "the token policy of the remote requires an expiration date without setting a \
             maximum lifetime, create a token on the remote and use that instead"
        ),
        None => Ok(None),
    }
}

/// Create an API token on a Proxmox VE remote, deleting one again whose returned ID is unusable.
///
/// The token gets the expiration date that the token policy of the remote requires, if any, and
/// privilege separation if the policy requires that.
async fn create_pve_token(
    client: &connection::PveClient,
    user: &Userid,
    token_name: &str,
    comment: Option<String>,
) -> Result<(Authid, String), Error> {
    let policy = pve_token_policy(client).await;
    let expire = pve_token_expire(client, policy.as_ref()).await?;
    let privsep = policy
        .as_ref()
        .and_then(|policy| policy.require_privilege_separation)
        .unwrap_or_default();

    let token = client
        .create_token(
            user.as_str(),
            token_name,
            pve_api_types::CreateToken {
                comment,
                expire,
                privsep: Some(privsep),
            },
        )
        .await
        .map_err(short_create_err)?;

    let authid: Authid = match token.full_tokenid.parse() {
        Ok(authid) => authid,
        Err(err) => {
            let cleanup = client.delete_token(user.as_str(), token_name).await;
            return Err(unusable_token_id_err(err, cleanup.is_ok()));
        }
    };

    if privsep {
        // A token with privilege separation only has the privileges of its own ACLs, limited to
        // those of its user. Grant it all of them, so it ends up with the privileges of its user,
        // like a token without privilege separation.
        let acl = pve_api_types::UpdateAcl {
            path: "/".to_string(),
            roles: vec!["Administrator".to_string()],
            tokens: Some(vec![authid.to_string()]),
            propagate: Some(true),
            delete: None,
            groups: None,
            users: None,
        };
        if let Err(err) = client.update_acl(acl).await {
            let cleanup = client.delete_token(user.as_str(), token_name).await;
            return Err(token_acl_err(err, cleanup.is_ok()));
        }
    }

    Ok((authid, token.value))
}

/// Create an admin API token on a Proxmox Backup Server remote, deleting one again whose returned
/// ID is unusable.
async fn create_pbs_token<C>(
    client: &pbs_client::PbsClient<C>,
    userid: &Userid,
    tokenname: &Tokenname,
    comment: Option<String>,
) -> Result<(Authid, String), Error>
where
    C: proxmox_client::HttpApiClient<Body = proxmox_http::Body>,
{
    let token = client
        .create_admin_token(
            userid.clone(),
            tokenname.clone(),
            pbs_client::CreateToken {
                comment,
                enable: Some(true),
                expire: None,
            },
        )
        .await
        .map_err(short_create_err)?;

    match token.tokenid.parse() {
        Ok(authid) => Ok((authid, token.value)),
        Err(err) => {
            let cleanup = client.delete_token(userid, tokenname).await;
            Err(unusable_token_id_err(err, cleanup.is_ok()))
        }
    }
}

/// Delete the API token the remote entry authenticates with on the remote itself.
async fn delete_remote_token(remote: &Remote) -> Result<(), Error> {
    let user = remote.authid.user();

    let token_name = remote
        .authid
        .tokenname()
        .ok_or_else(|| format_err!("Unable to find the token for the remote {:?}", remote.id))?;

    let short_delete_err = |err: proxmox_client::Error| -> Error {
        let message = format!("error deleting token: {}", remote_error::describe(&err));
        HttpError::new(remote_error::classify(&err).status(), message).into()
    };

    match remote.ty {
        RemoteType::Pve => connection::make_pve_client(remote)?
            .delete_token(user.as_str(), token_name.as_str())
            .await
            .map_err(short_delete_err),
        RemoteType::Pbs => connection::make_pbs_client(remote)?
            .delete_token(user, token_name)
            .await
            .map_err(short_delete_err),
    }
}

// FIXME: Support `OneOf` in schema so we can use a derived Updater for all product types?
// Otherwise we need to have a custom updater struct that covers all product remotes.
#[api(
    input: {
        properties: {
            id: { schema: REMOTE_ID_SCHEMA },
            updater: {
                flatten: true,
                type: RemoteUpdater,
            },
            delete: {
                description: "List of properties to delete.",
                type: Array,
                optional: true,
                items: {
                    type: DeletableRemoteProperty,
                }
            },
            digest: {
                optional: true,
                type: ConfigDigest,
            },
            "acl-digest": {
                optional: true,
                type: ConfigDigest,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{id}"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Update an existing managed remote. A move to another folder is refused if the access control
/// list changed since the one of `acl-digest`, against which the caller reviewed the move.
pub fn update_remote(
    id: String,
    updater: RemoteUpdater,
    delete: Option<Vec<DeletableRemoteProperty>>,
    digest: Option<ConfigDigest>,
    acl_digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    if let Some(authid) = &updater.authid {
        if !authid.is_token() {
            param_bail!("authid", "'{}' is not an API token", authid);
        }
    }

    let _remote_lock = pdm_config::remotes::lock_remote(&id)?;
    let locked = LockedPlacement::with_remotes(&app, auth_id(rpcenv)?)?;
    locked.check(&["resource", &id], PRIV_RESOURCE_MODIFY)?;
    if updater.folder.is_some()
        || delete
            .iter()
            .flatten()
            .any(|prop| *prop == DeletableRemoteProperty::Folder)
    {
        locked.check_home_change(updater.folder.as_deref())?;
    }
    let (current, config_digest) = locked.remote_config()?;
    config_digest.detect_modification(digest.as_ref())?;

    let mut remotes = current.clone();
    let entry = remotes
        .get_mut(&id)
        .ok_or_else(|| http_err!(NOT_FOUND, "no such remote {id:?}"))?;

    let old = entry.folder.clone();
    if let Some(delete) = delete {
        for delete_prop in delete {
            match delete_prop {
                DeletableRemoteProperty::Folder => entry.folder = None,
                DeletableRemoteProperty::WebUrl => {
                    entry.web_url = None;
                }
                DeletableRemoteProperty::Disable => {
                    entry.disable = None;
                }
            }
        }
    }

    if let Some(v) = updater.nodes {
        entry.nodes = v;
    }
    if let Some(v) = updater.authid {
        entry.authid = v;
    }
    if let Some(v) = updater.token {
        entry.token = v;
    }

    if updater.web_url.is_some() {
        entry.web_url = updater.web_url;
    }
    if updater.disable.is_some() {
        entry.disable = updater.disable;
    }
    if updater.folder.is_some() {
        entry.folder = updater.folder;
    }
    let new = entry.folder.clone();
    // Folder grants are only added under the folder lock held here, so the reviewed changes of
    // inherited permissions are the ones the move makes. Deleting a user or token removes its
    // entries under the ACL lock alone, which affects only the deleted auth ID.
    if let Some(reviewed) = acl_digest.filter(|_| old != new) {
        if proxmox_access_control::acl::config()?.1 != reviewed {
            http_bail!(CONFLICT, "permissions changed since the move was reviewed");
        }
    }
    pdm_config::remotes::save_config(remotes)?;
    if old != new {
        log::info!(
            "{} moved remote '{id}' from '{}' to '{}'",
            locked.auth_id(),
            old.as_deref().unwrap_or("/"),
            new.as_deref().unwrap_or("/")
        );
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            id: { schema: REMOTE_ID_SCHEMA },
            node: {
                type: String,
                format: &HOST_OPTIONAL_PORT_FORMAT,
                description: "Hostname of the configured node to probe.",
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{id}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Re-probe a configured node's TLS certificate without using the pinned fingerprint.
///
/// Lets clients detect a rotated certificate (the live connection only fails with an
/// ambiguous connect error) and decide whether to update the stored fingerprint. This
/// never changes the stored pin; updating it goes through `update_remote` after explicit
/// user confirmation.
pub async fn probe_remote_certificate(id: String, node: String) -> Result<TlsProbeOutcome, Error> {
    let endpoint = node.clone();
    let fingerprint = crate::remote_error::Fingerprint::Unknown;
    connection::run_remote_operation(&endpoint, fingerprint, async move {
        let (remotes, _) = pdm_config::remotes::config()?;
        let remote = get_remote(&remotes, &id)?;

        let node_url = remote
            .nodes
            .iter()
            .find(|n| n.hostname == node)
            .ok_or_else(|| {
                http_err!(NOT_FOUND, "node {node:?} not configured for remote {id:?}")
            })?;

        connection::probe_tls_connection(remote.ty, node_url.hostname.clone(), None).await
    })
    .await
}

#[api(
    protected: true,
    input: {
        properties: {
            id: { schema: REMOTE_ID_SCHEMA },
            "delete-token": {
                optional: true,
                default: false,
                description: "If true, deletes the API token on the remote.",
            }
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Remove a remote that this instance is managing.
pub async fn remove_remote(
    id: String,
    delete_token: bool,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    let _remote_lock = lock_remote_async(&id).await?;
    let caller = auth_id(rpcenv)?;
    let lock_for_removal = || -> Result<LockedPlacement, Error> {
        let locked = LockedPlacement::with_remotes(&app, caller.clone())?;
        locked.check(&["resource"], PRIV_RESOURCE_MODIFY)?;
        if locked
            .remotes()?
            .get(&id)
            .is_some_and(|r| r.folder.is_some())
        {
            locked.check_home_change(None)?;
        }
        Ok(locked)
    };

    if delete_token {
        let remote = {
            let locked = lock_for_removal()?;
            get_remote(locked.remotes()?, &id)?.clone()
        };

        delete_remote_token(&remote).await?;
    }

    let removed = {
        let locked = lock_for_removal()?;
        let mut remotes = locked.remotes()?.clone();
        let removed = remotes.remove(&id);
        if let Some(remote) = &removed {
            // Remove the permissions before the ID is free again, so that a failure keeps the
            // remote for a retry instead of passing them on to a new remote with the same ID.
            crate::acl::remove_acl_subtree(&format!("/resource/{id}"))?;
            pdm_config::remotes::save_config(remotes)?;
            if let Some(folder) = &remote.folder {
                log::info!("{caller} removed remote '{id}' from '{folder}'");
            }
        }
        removed.is_some()
    };

    if !removed {
        if delete_token {
            // Only an out-of-band edit can remove the entry underneath the per-remote lock, and
            // with the token already deleted the requested end state is reached.
            log::warn!("remote {id:?} vanished while its token was being deleted");
        } else {
            http_bail!(NOT_FOUND, "no such entry {id:?}");
        }
    }

    // A new remote with the same ID would show this data until it is refreshed.
    if let Err(err) = crate::api_cache::clear_remote(&id).await {
        log::error!("failed to clear the cached data of removed remote {id}: {err}");
    }

    // A new remote with the same ID would otherwise only fetch tasks newer than the old remote's.
    if let Err(err) = crate::remote_tasks::remove_remote(id.clone()).await {
        log::error!("failed to clean up the task cache of removed remote {id}: {err}");
    }

    // A new remote with the same ID would otherwise show the last collection of this one.
    if let Err(err) = crate::metric_collection::forget_remote(id.clone()).await {
        log::error!("failed to drop the metric collection state of removed remote {id}: {err}");
    }

    if let Err(err) = crate::remote_updates::forget_remote(&id).await {
        log::error!("failed to drop the cached updates of removed remote {id}: {err}");
    }

    // Drop any Ceph members that referenced this remote (and clusters left
    // empty). Best-effort: the remote is already gone, so a cleanup failure
    // must not fail the removal.
    if let Err(e) = crate::ceph::sweep::on_remote_removed(&id) {
        log::error!("failed to clean up ceph registry after removing remote {id}: {e}");
    }

    Ok(())
}

#[api(
    input: {
        properties: {
            id: { schema: REMOTE_ID_SCHEMA },
        },
    },
    returns: { type: pve_api_types::VersionResponse },
    access: {
        permission: &Permission::Privilege(&["resource", "{id}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Query the remote's version.
///
/// FIXME: Should we add an option to explicitly query the entire cluster to get a full version
/// overview?
pub async fn version(id: String) -> Result<pve_api_types::VersionResponse, Error> {
    let (remotes, _) = pdm_config::remotes::config()?;

    let remote = get_remote(&remotes, &id)?;
    match remote.ty {
        RemoteType::Pve => Ok(connection::make_pve_client(remote)?.version().await?),
        RemoteType::Pbs => Ok(connection::make_pbs_client(remote)?.version().await?),
    }
}

#[api(
    input: {
        properties: {
            id: { schema: REMOTE_ID_SCHEMA },
        },
    },
    returns: { type: Remote },
    access: {
        permission: &Permission::Privilege(&["resource", "{id}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get the Remote Configuration
pub fn remote_config(
    id: String,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Remote, Error> {
    let access = Access::new(rpcenv, &app)?;
    access.check_audit(&["resource", &id])?;
    let (remotes, digest) = access.remote_config()?;
    rpcenv["digest"] = digest.to_hex().into();
    Ok(visible_config(get_remote(remotes, &id)?, &access))
}

fn visible_config(remote: &Remote, access: &Access) -> Remote {
    let mut remote = remote.clone();
    remote.token.clear();
    remote.folder = access.visible_folder(remote.folder);
    remote
}

impl DataPoint for RemoteDatapoint {
    fn new(time: u64) -> Self {
        Self {
            time,
            ..Default::default()
        }
    }

    fn fields() -> &'static [&'static str] {
        &["metric-collection-response-time"]
    }

    fn set_field(&mut self, name: &str, value: f64) {
        if name == "metric-collection-response-time" {
            self.metric_collection_response_time = Some(value);
        }
    }
}

#[api(
    input: {
        properties: {
            id: {
                schema: REMOTE_ID_SCHEMA,
            },
            timeframe: {
                type: RrdTimeframe,
            },
            cf: {
                type: RrdMode,
            },
        },
    },
    returns: {
        type: Array,
        description: "A list remote RRD data points.",
        items: {
            type: RemoteDatapoint,
        }
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{id}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Read metric collection RRD data.
fn get_per_remote_rrd_data(
    id: String,
    timeframe: RrdTimeframe,
    cf: RrdMode,
) -> Result<Vec<RemoteDatapoint>, Error> {
    let (config, _) = pdm_config::remotes::config()?;
    if let Some(remote) = config.get(&id) {
        connection::ensure_remote_enabled(remote)?;
    }
    let base = format!("remotes/{id}");
    rrd_common::create_datapoints_from_rrd(&base, timeframe, cf)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashSet, VecDeque};
    use std::sync::Mutex;

    use anyhow::Error;
    use futures::future::{Pending, Ready, pending, ready};
    use http::{Method, StatusCode};
    use pdm_api_types::remotes::{Remote, RemoteType, RemoteUpdater};
    use proxmox_client::{
        Error as ClientError, HttpApiClient, HttpApiResponse, HttpApiResponseStream,
    };
    use proxmox_router::HttpError;
    use proxmox_section_config::typed::{ApiSectionDataEntry, SectionConfigData};
    use serde::Serialize;

    use super::{
        RemoteIterator, add_remote, create_pbs_token, create_pve_token, create_token_with_timeout,
        short_create_err, update_remote,
    };
    use crate::pbs_client::{CreateToken, PbsClient};
    use crate::remote_error;
    use pve_api_types::client::PveClientImpl;

    /// Parse a `remotes.cfg`-style string into a [`SectionConfigData`].
    fn parse_config(raw: &str) -> SectionConfigData<Remote> {
        Remote::parse_section_config("test", raw).expect("valid test config")
    }

    const TEST_CONFIG: &str = "\
pve: pve-prod
\tauthid admin@test!token
\tnodes 10.0.0.1
\ttoken secret

pve: pve-staging
\tauthid admin@test!token
\tnodes 10.0.0.2
\ttoken secret

pbs: pbs-backup
\tauthid backup@test!token
\tnodes 10.0.0.3
\ttoken secret

pbs: pbs-offsite
\tauthid backup@test!token
\tnodes 10.0.0.4
\ttoken secret
";

    #[tokio::test]
    async fn user_authid_needs_token_creation() {
        struct Defaults;
        impl crate::context::ContextFactory for Defaults {}
        use crate::context::ContextFactory as _;
        let app = Defaults.make_pdm_application().unwrap();

        let mut entry = parse_config(TEST_CONFIG).get("pve-prod").unwrap().clone();
        entry.id = "pve-new".to_string();
        entry.authid = "admin@test".parse().unwrap();

        let mut env = proxmox_router::cli::CliEnvironment::new();
        let error = add_remote(entry, None, &mut env, app.clone())
            .await
            .expect_err("a user without token creation was accepted");
        assert!(
            error
                .to_string()
                .contains("'admin@test' is not an API token")
        );

        let updater = RemoteUpdater {
            authid: Some("admin@test".parse().unwrap()),
            ..Default::default()
        };
        let error = update_remote(
            "pve-prod".to_string(),
            updater,
            None,
            None,
            None,
            &mut env,
            app,
        )
        .expect_err("a user was accepted as API token");
        assert!(
            error
                .to_string()
                .contains("'admin@test' is not an API token")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn token_creation_timeout_reports_uncertain_outcome() {
        let error = create_token_with_timeout(
            "pve.example.test:8006",
            std::future::pending::<Result<(), Error>>(),
        )
        .await
        .expect_err("pending token creation did not time out");
        let error = error
            .downcast::<HttpError>()
            .expect("timeout did not produce an HTTP error");

        assert_eq!(error.code, StatusCode::GATEWAY_TIMEOUT);
        assert!(error.message.contains("'pve.example.test:8006'"));
        assert!(error.message.contains("check whether the token exists"));
    }

    #[test]
    fn token_creation_errors_flag_uncertain_outcomes() {
        for error in [
            ClientError::Unauthorized,
            ClientError::Api(StatusCode::UNAUTHORIZED, "detail".into()),
        ] {
            assert_eq!(
                short_create_err(error).to_string(),
                "error creating token: authentication failed - the remote rejected the credentials"
            );
        }
        for (error, uncertain) in [
            (ClientError::Connect("detail".into()), false),
            (
                ClientError::Api(StatusCode::FORBIDDEN, "detail".into()),
                false,
            ),
            (
                ClientError::Api(StatusCode::BAD_REQUEST, "detail".into()),
                true,
            ),
            (
                ClientError::Api(StatusCode::BAD_GATEWAY, "detail".into()),
                true,
            ),
            (ClientError::Client("detail".into()), true),
            (ClientError::BadApi("detail".into(), None), true),
            (ClientError::Anyhow(anyhow::anyhow!("detail")), true),
        ] {
            let message = short_create_err(error).to_string();
            assert!(message.contains("detail"));
            assert_eq!(
                message.contains("check whether the token exists"),
                uncertain,
                "{message}"
            );
        }
        // answered like other failed requests while adding a remote, so a timeout is no 504
        let timeout = remote_error::Endpoint::new("pve1:8006", remote_error::Fingerprint::Unknown)
            .timeout_error(60);
        for (error, status) in [
            (ClientError::Unauthorized, StatusCode::BAD_GATEWAY),
            (
                ClientError::Api(StatusCode::NOT_IMPLEMENTED, "detail".into()),
                StatusCode::NOT_IMPLEMENTED,
            ),
            (
                ClientError::Api(StatusCode::BAD_REQUEST, "detail".into()),
                StatusCode::BAD_REQUEST,
            ),
            (timeout, StatusCode::BAD_GATEWAY),
        ] {
            let error = short_create_err(error);
            let code = error.downcast_ref::<HttpError>().map(|error| error.code);
            assert_eq!(code, Some(status), "{error}");
        }
    }

    /// Answers requests with scripted responses and records what was asked.
    struct ScriptedClient {
        requests: Mutex<Vec<(Method, String)>>,
        params: Mutex<Vec<Option<serde_json::Value>>>,
        responses: Mutex<VecDeque<Result<HttpApiResponse, ClientError>>>,
    }

    impl ScriptedClient {
        fn new(responses: Vec<Result<HttpApiResponse, ClientError>>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                params: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
            }
        }

        fn requests(&self) -> Vec<(Method, String)> {
            self.requests.lock().unwrap().clone()
        }

        /// The parameters of the request with the given method and path, in order.
        fn params(&self, method: Method, path: &str) -> Vec<Option<serde_json::Value>> {
            let requests = self.requests.lock().unwrap();
            let params = self.params.lock().unwrap();
            requests
                .iter()
                .zip(params.iter())
                .filter(|((m, p), _)| *m == method && p == path)
                .map(|(_, params)| params.clone())
                .collect()
        }
    }

    impl HttpApiClient for ScriptedClient {
        type ResponseFuture<'a>
            = Ready<Result<HttpApiResponse, ClientError>>
        where
            Self: 'a;
        type Body = proxmox_http::Body;
        type ResponseStreamFuture<'a>
            = Pending<Result<HttpApiResponseStream<Self::Body>, ClientError>>
        where
            Self: 'a;

        fn request<'a, T>(
            &'a self,
            method: Method,
            path_and_query: &'a str,
            params: Option<T>,
        ) -> Self::ResponseFuture<'a>
        where
            T: Serialize + 'a,
        {
            self.requests
                .lock()
                .unwrap()
                .push((method, path_and_query.to_string()));
            self.params
                .lock()
                .unwrap()
                .push(params.map(|params| serde_json::to_value(params).unwrap()));
            ready(
                self.responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected API request"),
            )
        }

        fn streaming_request<'a, T>(
            &'a self,
            _method: Method,
            _path_and_query: &'a str,
            _params: Option<T>,
        ) -> Self::ResponseStreamFuture<'a>
        where
            T: Serialize + 'a,
        {
            pending()
        }
    }

    fn extjs_response(body: &str) -> HttpApiResponse {
        HttpApiResponse {
            status: 200,
            content_type: Some("application/json".to_string()),
            body: body.as_bytes().to_vec(),
        }
    }

    #[tokio::test]
    async fn pbs_acl_rejection_reports_cleanup_outcome() {
        for cleanup_succeeds in [true, false] {
            let cleanup = if cleanup_succeeds {
                Ok(extjs_response(r#"{"data":null,"success":true}"#))
            } else {
                Err(deletion_failure())
            };
            let client = PbsClient(ScriptedClient::new(vec![
                Ok(extjs_response(
                    r#"{"data":{"tokenid":"root@pam!pdm","value":"created-secret"},"success":true}"#,
                )),
                Ok(extjs_response(
                    r#"{"success":false,"status":403,"message":"no permission","data":null}"#,
                )),
                cleanup,
            ]));

            let error = client
                .create_admin_token(
                    "root@pam".parse().unwrap(),
                    pbs_api_types::Tokenname::try_from("pdm".to_string()).unwrap(),
                    CreateToken {
                        comment: None,
                        enable: Some(true),
                        expire: None,
                    },
                )
                .await
                .expect_err("rejected ACL must fail token creation");

            if cleanup_succeeds {
                assert!(matches!(error, ClientError::Api(StatusCode::FORBIDDEN, _)));
            } else {
                let message = short_create_err(error).to_string();
                assert!(message.contains("no permission"));
                assert!(message.contains("deletion failed"));
                assert!(message.contains("could not be confirmed"));
                assert_eq!(message.matches("before retrying").count(), 1);
            }
            assert_eq!(
                client.0.requests(),
                [
                    (
                        Method::POST,
                        "/api2/extjs/access/users/root@pam/token/pdm".to_string()
                    ),
                    (Method::PUT, "/api2/extjs/access/acl".to_string()),
                    (
                        Method::DELETE,
                        "/api2/extjs/access/users/root%40pam/token/pdm".to_string()
                    ),
                ]
            );
        }
    }

    const PVE_USER_TOKEN_PATH: &str = "/api2/extjs/access/users/root%40pam/token/pdm";
    const PVE_CLUSTER_OPTIONS_PATH: &str = "/api2/extjs/cluster/options";
    const PVE_NODE_TIME_PATH: &str = "/api2/extjs/nodes/localhost/time";
    const NO_TOKEN_POLICY: &str = r#"{"data":{"allowed-tags":[]},"success":true}"#;
    const PVE_CREATED_TOKEN: &str =
        r#"{"data":{"full-tokenid":"root@pam!pdm","info":{},"value":"secret"},"success":true}"#;

    fn token_policy(policy: &str) -> String {
        format!(r#"{{"data":{{"allowed-tags":[],"token-policy":{{{policy}}}}},"success":true}}"#)
    }

    /// The parameters of the token creation request.
    fn pve_create_params(client: &ScriptedClient) -> serde_json::Value {
        let mut params = client.params(Method::POST, PVE_USER_TOKEN_PATH);
        assert_eq!(params.len(), 1);
        params.remove(0).expect("token creation without parameters")
    }

    #[tokio::test]
    async fn pve_token_expiry_follows_the_token_policy() {
        let now = 1_800_000_000;
        let node_time = format!(
            r#"{{"data":{{"time":{now},"localtime":{now},"timezone":"UTC"}},"success":true}}"#
        );
        // policy read result, expected expiration date, whether the remote time is read
        let cases = [
            (Ok(extjs_response(NO_TOKEN_POLICY)), None, false),
            (
                Ok(extjs_response(&token_policy(r#""require-expiry":"0""#))),
                None,
                false,
            ),
            (
                Ok(extjs_response(&token_policy(
                    r#""max-lifetime":"86400","default-to-max-lifetime":"1""#,
                ))),
                None,
                false,
            ),
            (
                Ok(extjs_response(&token_policy(r#""max-lifetime":"86400""#))),
                Some(now + 86400),
                true,
            ),
            // an unreadable policy counts as none, the remote enforces its policy in any case
            (
                Err(ClientError::Api(StatusCode::FORBIDDEN, "denied".into())),
                None,
                false,
            ),
        ];

        for (policy, expire, reads_time) in cases {
            let mut responses = vec![policy];
            if reads_time {
                responses.push(Ok(extjs_response(&node_time)));
            }
            responses.push(Ok(extjs_response(PVE_CREATED_TOKEN)));
            let client = PveClientImpl(ScriptedClient::new(responses));

            let (authid, secret) =
                create_pve_token(&client, &"root@pam".parse().unwrap(), "pdm", None)
                    .await
                    .expect("token creation failed");
            assert_eq!(authid.to_string(), "root@pam!pdm");
            assert_eq!(secret, "secret");

            let params = pve_create_params(&client.0);
            assert_eq!(params.get("expire").and_then(|v| v.as_u64()), expire);
            assert_eq!(params["privsep"], false);

            let mut requests = vec![(Method::GET, PVE_CLUSTER_OPTIONS_PATH.to_string())];
            if reads_time {
                requests.push((Method::GET, PVE_NODE_TIME_PATH.to_string()));
            }
            requests.push((Method::POST, PVE_USER_TOKEN_PATH.to_string()));
            assert_eq!(client.0.requests(), requests);
        }
    }

    const PVE_ACL_PATH: &str = "/api2/extjs/access/acl";

    #[tokio::test]
    async fn pve_token_privilege_separation_follows_the_token_policy() {
        let client = PveClientImpl(ScriptedClient::new(vec![
            Ok(extjs_response(&token_policy(
                r#""require-privilege-separation":"1""#,
            ))),
            Ok(extjs_response(PVE_CREATED_TOKEN)),
            Ok(extjs_response(r#"{"data":null,"success":true}"#)),
        ]));

        let (authid, secret) = create_pve_token(&client, &"root@pam".parse().unwrap(), "pdm", None)
            .await
            .expect("token creation failed");
        assert_eq!(authid.to_string(), "root@pam!pdm");
        assert_eq!(secret, "secret");

        assert_eq!(pve_create_params(&client.0)["privsep"], true);
        assert_eq!(
            client.0.params(Method::PUT, PVE_ACL_PATH),
            [Some(serde_json::json!({
                "path": "/",
                "roles": ["Administrator"],
                "tokens": ["root@pam!pdm"],
                "propagate": true,
            }))]
        );
        assert_eq!(
            client.0.requests(),
            [
                (Method::GET, PVE_CLUSTER_OPTIONS_PATH.to_string()),
                (Method::POST, PVE_USER_TOKEN_PATH.to_string()),
                (Method::PUT, PVE_ACL_PATH.to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn pve_token_acl_rejection_deletes_the_token_again() {
        for (deletion, wording) in [
            (
                Ok(extjs_response(r#"{"data":null,"success":true}"#)),
                "token was deleted",
            ),
            (Err(deletion_failure()), "could not be confirmed"),
        ] {
            let client = PveClientImpl(ScriptedClient::new(vec![
                Ok(extjs_response(&token_policy(
                    r#""require-privilege-separation":"1""#,
                ))),
                Ok(extjs_response(PVE_CREATED_TOKEN)),
                Ok(extjs_response(
                    r#"{"success":false,"status":403,"message":"no permission","data":null}"#,
                )),
                deletion,
            ]));

            let error = create_pve_token(&client, &"root@pam".parse().unwrap(), "pdm", None)
                .await
                .expect_err("token without privileges was accepted");

            let message = error.to_string();
            assert!(message.contains("requires privilege separation"));
            assert!(message.contains("no permission"));
            assert!(message.contains(wording));
            assert_eq!(
                client.0.requests(),
                [
                    (Method::GET, PVE_CLUSTER_OPTIONS_PATH.to_string()),
                    (Method::POST, PVE_USER_TOKEN_PATH.to_string()),
                    (Method::PUT, PVE_ACL_PATH.to_string()),
                    (Method::DELETE, PVE_USER_TOKEN_PATH.to_string()),
                ]
            );
        }
    }

    #[tokio::test]
    async fn pve_token_expiry_without_maximum_is_refused() {
        let client = PveClientImpl(ScriptedClient::new(vec![Ok(extjs_response(
            &token_policy(r#""require-expiry":"1""#),
        ))]));

        let error = create_pve_token(&client, &"root@pam".parse().unwrap(), "pdm", None)
            .await
            .expect_err("token without expiration date was created");

        assert!(error.to_string().contains("requires an expiration date"));
        assert_eq!(
            client.0.requests(),
            [(Method::GET, PVE_CLUSTER_OPTIONS_PATH.to_string())]
        );
    }

    fn deletion_failure() -> ClientError {
        ClientError::Api(
            StatusCode::INTERNAL_SERVER_ERROR,
            "deletion failed".to_string(),
        )
    }

    #[tokio::test]
    async fn pve_unusable_token_id_deletes_the_token_again() {
        for (deletion, wording) in [
            (
                Ok(extjs_response(r#"{"data":null,"success":true}"#)),
                "token was deleted",
            ),
            (Err(deletion_failure()), "could not be confirmed"),
        ] {
            let client = PveClientImpl(ScriptedClient::new(vec![
                Ok(extjs_response(NO_TOKEN_POLICY)),
                Ok(extjs_response(
                    r#"{"data":{"full-tokenid":"garbage","info":{},"value":"secret"},"success":true}"#,
                )),
                deletion,
            ]));

            let error = create_pve_token(&client, &"root@pam".parse().unwrap(), "pdm", None)
                .await
                .expect_err("unusable token ID was accepted");

            assert!(error.to_string().contains("unusable token ID"));
            assert!(error.to_string().contains(wording));
            assert_eq!(
                client.0.requests(),
                [
                    (Method::GET, PVE_CLUSTER_OPTIONS_PATH.to_string()),
                    (Method::POST, PVE_USER_TOKEN_PATH.to_string()),
                    (Method::DELETE, PVE_USER_TOKEN_PATH.to_string()),
                ]
            );
        }
    }

    #[tokio::test]
    async fn pbs_unusable_token_id_deletes_the_token_again() {
        for (deletion, wording) in [
            (
                Ok(extjs_response(r#"{"data":null,"success":true}"#)),
                "token was deleted",
            ),
            (Err(deletion_failure()), "could not be confirmed"),
        ] {
            let client = PbsClient(ScriptedClient::new(vec![
                Ok(extjs_response(
                    r#"{"data":{"tokenid":"garbage","value":"secret"},"success":true}"#,
                )),
                Ok(extjs_response(r#"{"data":null,"success":true}"#)),
                deletion,
            ]));

            let error = create_pbs_token(
                &client,
                &"root@pam".parse().unwrap(),
                &pbs_api_types::Tokenname::try_from("pdm".to_string()).unwrap(),
                None,
            )
            .await
            .expect_err("unusable token ID was accepted");

            assert!(error.to_string().contains("unusable token ID"));
            assert!(error.to_string().contains(wording));
            assert_eq!(
                client.0.requests(),
                [
                    (
                        Method::POST,
                        "/api2/extjs/access/users/root@pam/token/pdm".to_string()
                    ),
                    (Method::PUT, "/api2/extjs/access/acl".to_string()),
                    (
                        Method::DELETE,
                        "/api2/extjs/access/users/root%40pam/token/pdm".to_string()
                    ),
                ]
            );
        }
    }

    #[test]
    fn type_and_name_filters_intersect() {
        let filter: HashSet<&str> = ["pve-prod", "pve-enoent"].into_iter().collect();

        let names: Vec<String> = RemoteIterator::from_config(parse_config(TEST_CONFIG))
            .remote_type(RemoteType::Pve)
            .name_filter(&filter)
            .into_names()
            .collect();

        assert_eq!(names, ["pve-prod"]);
    }

    #[test]
    fn iterator_skips_only_disabled_remotes() {
        let mut config = parse_config(TEST_CONFIG);
        config.get_mut("pve-staging").unwrap().disable = Some(true);
        config.get_mut("pbs-offsite").unwrap().disable = Some(false);

        let names: HashSet<String> = RemoteIterator::from_config(config).into_names().collect();
        assert_eq!(
            names,
            ["pve-prod", "pbs-backup", "pbs-offsite"]
                .map(String::from)
                .into()
        );
    }

    #[test]
    fn into_remotes_preserves_parsed_fields() {
        let remotes: Vec<Remote> = RemoteIterator::from_config(parse_config(TEST_CONFIG))
            .remote_type(RemoteType::Pbs)
            .into_remotes()
            .collect();

        assert_eq!(remotes.len(), 2);
        assert_eq!(remotes[0].id, "pbs-backup");
        assert_eq!(remotes[0].authid.to_string(), "backup@test!token");
        assert_eq!(remotes[1].id, "pbs-offsite");
    }

    #[test]
    fn empty_config() {
        let count = RemoteIterator::from_config(SectionConfigData::default())
            .remote_type(RemoteType::Pve)
            .into_names()
            .count();

        assert_eq!(count, 0);
    }

    #[test]
    fn get_remote_for_node_refuses_aliases() {
        let config = parse_config(TEST_CONFIG);

        let pve = super::get_remote_for_node(&config, "pve-prod", "pve1").unwrap();
        assert_eq!(pve.id, "pve-prod");

        let err = super::get_remote_for_node(&config, "pve-prod", "localhost")
            .unwrap_err()
            .downcast::<HttpError>()
            .unwrap();
        assert_eq!(err.code, StatusCode::NOT_FOUND);
        assert_eq!(err.message, "no such node 'localhost'");

        let pbs = super::get_remote_for_node(&config, "pbs-backup", "localhost").unwrap();
        assert_eq!(pbs.id, "pbs-backup");

        let err = super::get_remote_for_node(&config, "pbs-backup", "pbs1")
            .unwrap_err()
            .downcast::<HttpError>()
            .unwrap();
        assert_eq!(err.code, StatusCode::NOT_FOUND);
        assert_eq!(err.message, "no such node 'pbs1'");

        for node in ["pve1", "localhost"] {
            let err = super::get_remote_for_node(&config, "no-such-remote", node)
                .unwrap_err()
                .downcast::<HttpError>()
                .unwrap();
            assert_eq!(err.code, StatusCode::NOT_FOUND);
        }
    }
}
