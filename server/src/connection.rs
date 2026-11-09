//! Create API clients for remotes
//!
//! Make sure to call [`context::init`] before using the `make_*` helpers.

use std::collections::HashMap;
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::sync::Once;
use std::time::{Duration, SystemTime};

use anyhow::{Error, bail, format_err};
use futures::StreamExt;
use http::uri::Authority;
use http::{Method, StatusCode};
use http_body_util::BodyExt;
use openssl::x509::X509StoreContextRef;
use serde::Serialize;

use proxmox_acme_api::CertificateInfo;
use proxmox_client::{Client, HttpApiClient, HttpApiResponse, HttpApiResponseStream, TlsOptions};
use proxmox_router::{HttpError, http_err};
use proxmox_time::epoch_i64;

use pdm_api_types::remotes::{
    NodeUrl, REMOTE_ONBOARDING_TIMEOUT_SECS, Remote, RemoteType, TlsProbeOutcome,
};
use pve_api_types::client::PveClientImpl;

use crate::context;
use crate::pbs_client::PbsClient;
use crate::remote_cache::ConnectionState;
use crate::remote_error::{self, Endpoint, FailureKind, Fingerprint};

/// Deadline for one complete remote onboarding operation.
pub const ONBOARDING_TIMEOUT: Duration = Duration::from_secs(REMOTE_ONBOARDING_TIMEOUT_SECS);

/// Run one complete operation against a remote that is being onboarded or probed, within the
/// onboarding deadline.
///
/// The clients used for onboarding do not know the endpoint, so a failed request is described
/// with it and the `fingerprint` it accepts here, and answered like other failed requests to
/// remotes. Nothing after the operation checks the error of the request, it only goes to the
/// person adding the remote.
pub async fn run_remote_operation<T>(
    endpoint: &str,
    fingerprint: Fingerprint,
    future: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    match tokio::time::timeout(ONBOARDING_TIMEOUT, future).await {
        Ok(result) => {
            result.map_err(|err| onboarding_http_error(&Endpoint::new(endpoint, fingerprint), err))
        }
        Err(_) => {
            let limit = ONBOARDING_TIMEOUT.as_secs();
            Err(http_err!(
                GATEWAY_TIMEOUT,
                "remote operation for '{endpoint}' timed out after {limit} seconds"
            ))
        }
    }
}

/// The error to answer with for an operation against a remote that is being onboarded or probed,
/// which failed at `endpoint`: like other failed requests to remotes, with the status of
/// [`onboarding_status`].
pub fn onboarding_http_error(endpoint: &Endpoint, err: Error) -> Error {
    match remote_error::classify_error(&err) {
        Some(kind) if !err.is::<HttpError>() => {
            HttpError::new(onboarding_status(kind), endpoint.describe_error(&err)).into()
        }
        _ => err,
    }
}

/// The status to answer with for a request to a remote that is being onboarded or probed and failed
/// like `kind`: that of other failed requests to remotes, except that a request that timed out
/// answers 502, as the add-remote wizard takes 504 for the onboarding deadline.
pub fn onboarding_status(kind: FailureKind) -> StatusCode {
    match kind {
        FailureKind::TimedOut => StatusCode::BAD_GATEWAY,
        kind => kind.status(),
    }
}

/// Connection Info returned from [`prepare_connect_client`]
struct ConnectInfo {
    prefix: String,
    perl_compat: bool,
    pve_compat: bool,
    default_port: u16,
}

impl ConnectInfo {
    fn for_remote(remote: &Remote) -> Self {
        let (prefix, perl_compat, pve_compat) = match remote.ty {
            RemoteType::Pve => ("PVEAPIToken".to_string(), true, true),
            RemoteType::Pbs => ("PBSAPIToken".to_string(), false, false),
        };

        ConnectInfo {
            prefix,
            perl_compat,
            pve_compat,
            default_port: remote.ty.default_port(),
        }
    }
}
///
/// Returns a [`proxmox_client::Client`] set up to connect to a specific node.
fn prepare_connect_client_to_node(
    node: &NodeUrl,
    default_port: u16,
    pve_compat: bool,
) -> Result<Client, Error> {
    let mut options = TlsOptions::default();

    if let Some(fp) = &node.fingerprint {
        options = TlsOptions::parse_fingerprint(fp)?;
    }

    let host_port: Authority = node.hostname.parse()?;

    let uri: http::uri::Uri = format!(
        "https://{}:{}",
        host_port.host(),
        host_port.port_u16().unwrap_or(default_port)
    )
    .parse()?;

    let mut client =
        proxmox_client::Client::with_options(uri.clone(), options, Default::default())?;
    client.set_pve_compatibility(pve_compat);
    Ok(client)
}

/// The endpoint of `node` that `client` connects to, to describe failed requests with.
fn endpoint(client: &Client, node: &NodeUrl, fingerprint: fn(bool) -> Fingerprint) -> Endpoint {
    let authority = match client.api_url().authority() {
        Some(authority) => authority.to_string(),
        None => node.hostname.clone(),
    };
    Endpoint::new(authority, fingerprint(node.fingerprint.is_some()))
}

fn find_node<'a>(remote: &'a Remote, target_endpoint: Option<&str>) -> Result<&'a NodeUrl, Error> {
    remote
        .nodes
        .iter()
        .find(|endpoint| match target_endpoint {
            Some(target) => target == endpoint.hostname,
            None => true,
        })
        .map(|node| &**node)
        .ok_or_else(|| match target_endpoint {
            Some(endpoint) => format_err!("{endpoint} not configured for remote"),
            None => format_err!("no nodes configured for remote"),
        })
}

/// Returns a [`proxmox_client::Client`] and connection info required to set token authentication
/// data for the [`pdm_api_types::Remote`].
fn prepare_connect_client(
    remote: &Remote,
    target_endpoint: Option<&str>,
) -> Result<(Client, ConnectInfo), Error> {
    let node = find_node(remote, target_endpoint)?;

    let info = ConnectInfo::for_remote(remote);

    let client = prepare_connect_client_to_node(node, info.default_port, info.pve_compat)?;

    Ok((client, info))
}

/// Constructs a [`Client`] for the given [`Remote`] for an API token
///
/// It does not actually opens a connection there, but prepares the client with the correct
/// authentication information and settings for the [`RemoteType`]
fn connect(remote: &Remote, target_endpoint: Option<&str>) -> Result<Client, anyhow::Error> {
    let (client, info) = prepare_connect_client(remote, target_endpoint)?;
    let token = pdm_config::remotes::get_secret_token(remote)?;

    client.set_authentication(proxmox_client::Token {
        userid: remote.authid.to_string(),
        value: token,
        prefix: info.prefix,
        perl_compat: info.perl_compat,
    });
    Ok(client)
}

/// Returns a [`MultiClient`] and connection info required to set token authentication
/// data for the [`pdm_api_types::Remote`].
fn prepare_connect_multi_client(remote: &Remote) -> Result<(MultiClient, ConnectInfo), Error> {
    if remote.nodes.is_empty() {
        bail!("no nodes configured for remote");
    };

    let info = ConnectInfo::for_remote(remote);

    let mut clients = Vec::new();

    for node in &remote.nodes {
        let client = prepare_connect_client_to_node(node, info.default_port, info.pve_compat)?;
        clients.push(MultiClientEntry {
            endpoint: endpoint(&client, node, Fingerprint::Stored),
            client: Arc::new(client),
            hostname: node.hostname.clone(),
        });
    }

    Ok((MultiClient::new(remote.id.clone(), clients), info))
}

/// Like [`connect()`], but with failover support for remotes which can have multiple nodes.
fn multi_connect(remote: &Remote, token: String) -> Result<MultiClient, anyhow::Error> {
    let (client, info) = prepare_connect_multi_client(remote)?;

    client.for_each_client(|client| {
        client.set_authentication(proxmox_client::Token {
            userid: remote.authid.to_string(),
            value: token.clone(),
            prefix: info.prefix.clone(),
            perl_compat: info.perl_compat,
        });
    });

    Ok(client)
}

/// Constructs a [`Client`] for the given [`Remote`] for an API token or user
///
/// In case the remote has a user configured (instead of an API token), it will connect and get a
/// ticket, so that further connections are properly authenticated. Otherwise it behaves
/// identically as [`connect`].
///
/// This is intended for API calls that accept a user in addition to tokens.
///
/// Note: currently does not support two factor authentication.
async fn connect_or_login(
    remote: &Remote,
    target_endpoint: Option<&str>,
) -> Result<Client, anyhow::Error> {
    if remote.authid.is_token() {
        connect(remote, target_endpoint)
    } else {
        let (client, _info) = prepare_connect_client(remote, target_endpoint)?;
        match client
            .login(proxmox_login::Login::new(
                client.api_url().to_string(),
                remote.authid.to_string(),
                remote.token.to_string(),
            ))
            .await
        {
            Ok(Some(_)) => bail!("two factor auth not supported"),
            Ok(None) => {}
            Err(err) => {
                // logins are only used for remotes that are being added
                let node = find_node(remote, target_endpoint)?;
                let endpoint = endpoint(&client, node, Fingerprint::Given);
                return Err(endpoint.annotate(err, None).into());
            }
        }
        Ok(client)
    }
}

/// Abstract factory for creating remote clients.
#[async_trait::async_trait]
pub trait ClientFactory {
    /// Create a new API client for PVE remotes
    fn make_pve_client(&self, remote: &Remote) -> Result<Arc<PveClient>, Error>;

    /// Create a new API client for PBS remotes
    fn make_pbs_client(&self, remote: &Remote) -> Result<Box<PbsClient>, Error>;

    /// Create a new API client for PVE remotes, but with a specific endpoint.
    fn make_pve_client_with_endpoint(
        &self,
        remote: &Remote,
        target_endpoint: Option<&str>,
    ) -> Result<Arc<PveClient>, Error>;

    /// Create a new API client for PVE remotes, but with a specific endpoint.
    ///
    /// The default implementation ignores the `node` parameter and forwards to
    /// `make_pve_client()`.
    fn make_pve_client_with_node(
        &self,
        remote: &Remote,
        node: &str,
    ) -> Result<Arc<PveClient>, Error> {
        let _ = node;
        self.make_pve_client(remote)
    }

    /// Create a new API client for PVE remotes.
    ///
    /// In case the remote has a user configured (instead of an API token), it will connect and get
    /// a ticket, so that further connections are properly authenticated. Otherwise it behaves
    /// identically as [`make_pve_client`].
    ///
    /// This is intended for API calls that accept a user in addition to tokens.
    ///
    /// Note: currently does not support two factor authentication.
    async fn make_pve_client_and_login(&self, remote: &Remote) -> Result<Arc<PveClient>, Error>;

    /// Create a new API client for PBS remotes.
    ///
    /// In case the remote has a user configured (instead of an API token), it will connect and get
    /// a ticket, so that further connections are properly authenticated. Otherwise it behaves
    /// identically as [`make_pbs_client`].
    ///
    /// This is intended for API calls that accept a user in addition to tokens.
    ///
    /// Note: currently does not support two factor authentication.
    async fn make_pbs_client_and_login(
        &self,
        remote: &Remote,
    ) -> Result<Box<PbsClient<Client>>, Error>;

    /// Create a raw API client, also used for onboarding disabled remotes.
    fn make_raw_client(&self, remote: &Remote) -> Result<Box<Client>, Error>;

    /// Create a raw API client for a specific endpoint, or the first configured one when
    /// `target_endpoint` is `None`.
    fn make_raw_client_with_endpoint(
        &self,
        remote: &Remote,
        target_endpoint: Option<&str>,
    ) -> Result<Box<Client>, Error> {
        match target_endpoint {
            None => self.make_raw_client(remote),
            Some(_) => bail!("not implemented"),
        }
    }
}

/// Default production client factory
pub struct DefaultClientFactory;

pub(crate) fn ensure_remote_enabled(remote: &Remote) -> Result<(), Error> {
    if remote.is_disabled() {
        return Err(http_err!(FORBIDDEN, "remote '{}' is disabled", remote.id));
    }
    Ok(())
}

/// Keep a discovered node or console ticket bound to its original connection target.
pub(crate) fn check_dispatch_target(original: &Remote, current: &Remote) -> Result<(), Error> {
    ensure_remote_enabled(current)?;
    if current.ty != original.ty
        || current.nodes != original.nodes
        || current.authid != original.authid
        || current.token != original.token
    {
        return Err(http_err!(
            CONFLICT,
            "remote configuration changed during discovery"
        ));
    }
    Ok(())
}

pub type PveClient = dyn pve_api_types::client::PveClient + Send + Sync;

/// A cached client for a remote (to reuse connections and share info about connection issues in
/// remotes with multiple nodes...).
struct ClientEntry<T: ?Sized> {
    last_used: SystemTime,
    client: Arc<T>,
    remote: Remote,
    token: String,
}

/// Contains the cached clients and handle to the future dealing with timing them out.
#[derive(Default)]
struct ConnectionCache {
    pve_clients: StdMutex<HashMap<String, ClientEntry<PveClient>>>,
}

/// This cache is a singleton.
static CONNECTION_CACHE: LazyLock<ConnectionCache> = LazyLock::new(Default::default);
static CLEANUP_FUTURE_STARTED: Once = Once::new();

impl ConnectionCache {
    const CLEANUP_INTERVAL: Duration = Duration::from_secs(30);
    const STALE_TIMEOUT: Duration = Duration::from_secs(30);

    /// Access the cache
    fn get() -> &'static Self {
        let this = &CONNECTION_CACHE;
        this.init();
        this
    }

    /// If it hasn't already, spawn the cleanup future.
    fn init(&self) {
        CLEANUP_FUTURE_STARTED.call_once(|| {
            tokio::spawn(async move {
                let future = pin!(CONNECTION_CACHE.cleanup_future());
                let abort_future = pin!(proxmox_daemon::shutdown_future());
                futures::future::select(future, abort_future).await;
            });
        });
    }

    /// Run a cleanup operation every 30 seconds.
    async fn cleanup_future(&self) {
        loop {
            tokio::time::sleep(Self::CLEANUP_INTERVAL).await;
            self.cleanup_cycle();
        }
    }

    /// Clean out cached clients older than 30 seconds.
    fn cleanup_cycle(&self) {
        let oldest_time = SystemTime::now() - Self::STALE_TIMEOUT;
        self.pve_clients
            .lock()
            .unwrap()
            .retain(|_remote_name, client| client.last_used >= oldest_time)
    }

    fn make_pve_client(&self, remote: &Remote) -> Result<Arc<PveClient>, anyhow::Error> {
        // The remote config only holds a placeholder for the stored secret, so a changed token
        // does not show in `remote`.
        let token = pdm_config::remotes::get_secret_token(remote)?;

        let mut pve_clients = self.pve_clients.lock().unwrap();
        if let Some(client) = pve_clients.get_mut(&remote.id) {
            // Verify the remote is still the same:
            if client.remote == *remote && client.token == token {
                client.last_used = SystemTime::now();
                return Ok(Arc::clone(&client.client));
            }
        }

        let client: Arc<PveClient> = Arc::new(PveClientImpl(crate::connection::multi_connect(
            remote,
            token.clone(),
        )?));
        pve_clients.insert(
            remote.id.clone(),
            ClientEntry {
                last_used: SystemTime::now(),
                client: Arc::clone(&client),
                remote: remote.clone(),
                token,
            },
        );
        Ok(client)
    }
}

#[async_trait::async_trait]
impl ClientFactory for DefaultClientFactory {
    fn make_pve_client(&self, remote: &Remote) -> Result<Arc<PveClient>, Error> {
        ensure_remote_enabled(remote)?;
        ConnectionCache::get().make_pve_client(remote)
    }

    fn make_raw_client(&self, remote: &Remote) -> Result<Box<Client>, Error> {
        self.make_raw_client_with_endpoint(remote, None)
    }

    fn make_raw_client_with_endpoint(
        &self,
        remote: &Remote,
        target_endpoint: Option<&str>,
    ) -> Result<Box<Client>, Error> {
        Ok(Box::new(crate::connection::connect(
            remote,
            target_endpoint,
        )?))
    }

    fn make_pbs_client(&self, remote: &Remote) -> Result<Box<PbsClient>, Error> {
        ensure_remote_enabled(remote)?;
        let token = pdm_config::remotes::get_secret_token(remote)?;
        let client = crate::connection::multi_connect(remote, token)?;
        Ok(Box::new(PbsClient(client)))
    }

    fn make_pve_client_with_endpoint(
        &self,
        remote: &Remote,
        target_endpoint: Option<&str>,
    ) -> Result<Arc<PveClient>, Error> {
        ensure_remote_enabled(remote)?;
        let client = crate::connection::connect(remote, target_endpoint)?;
        let endpoint = endpoint(
            &client,
            find_node(remote, target_endpoint)?,
            Fingerprint::Stored,
        );
        Ok(make_single_endpoint_pve_client(client, endpoint))
    }

    fn make_pve_client_with_node(
        &self,
        remote: &Remote,
        node: &str,
    ) -> Result<Arc<PveClient>, Error> {
        match reachable_endpoint_of_node(&remote.id, node) {
            Some(hostname) => self.make_pve_client_with_endpoint(remote, Some(&hostname)),
            None => self.make_pve_client(remote),
        }
    }

    async fn make_pve_client_and_login(&self, remote: &Remote) -> Result<Arc<PveClient>, Error> {
        let client = connect_or_login(remote, None).await?;
        Ok(Arc::new(PveClientImpl(client)))
    }

    async fn make_pbs_client_and_login(
        &self,
        remote: &Remote,
    ) -> Result<Box<PbsClient<Client>>, Error> {
        let client = connect_or_login(remote, None).await?;
        Ok(Box::new(PbsClient(client)))
    }
}

/// Create a new API client for PVE remotes
pub fn make_pve_client(remote: &Remote) -> Result<Arc<PveClient>, Error> {
    context::pdm_application()
        .client_factory()
        .make_pve_client(remote)
}

/// Create a new API client for PVE remotes, but for a specific endpoint
pub fn make_pve_client_with_endpoint(
    remote: &Remote,
    target_endpoint: Option<&str>,
) -> Result<Arc<PveClient>, Error> {
    context::pdm_application()
        .client_factory()
        .make_pve_client_with_endpoint(remote, target_endpoint)
}

/// Remember whether `hostname` of `remote` answered, so that later requests choose their endpoints
/// accordingly.
fn set_host_reachability(remote: &str, hostname: &str, state: ConnectionState) {
    if let Ok(mut cache) = crate::remote_cache::RemoteMappingCache::write() {
        cache.mark_host_reachable(remote, hostname, state);
        let _ = cache.save();
    }
}

/// The endpoint of `node` of `remote`, if the node is known and its endpoint reachable.
fn reachable_endpoint_of_node(remote: &str, node: &str) -> Option<String> {
    crate::remote_cache::RemoteMappingCache::get()
        .info_by_node_name(remote, node)
        .filter(|info| info.is_reachable())
        .map(|info| info.hostname.clone())
}

/// Create a new API client for PVE remotes and try to make it connect to a specific *node*.
pub fn make_pve_client_with_node(remote: &Remote, node: &str) -> Result<Arc<PveClient>, Error> {
    context::pdm_application()
        .client_factory()
        .make_pve_client_with_node(remote, node)
}

/// Create a new API client for PBS remotes
pub fn make_pbs_client(remote: &Remote) -> Result<Box<PbsClient>, Error> {
    context::pdm_application()
        .client_factory()
        .make_pbs_client(remote)
}

pub fn make_raw_client(remote: &Remote) -> Result<Box<Client>, Error> {
    make_raw_client_with_endpoint(remote, None)
}

/// Create a raw API client for a specific configured endpoint of `remote`.
pub fn make_raw_client_with_endpoint(
    remote: &Remote,
    target_endpoint: Option<&str>,
) -> Result<Box<Client>, Error> {
    ensure_remote_enabled(remote)?;
    context::pdm_application()
        .client_factory()
        .make_raw_client_with_endpoint(remote, target_endpoint)
}

fn make_unchecked_raw_client(remote: &Remote) -> Result<Box<Client>, Error> {
    context::pdm_application()
        .client_factory()
        .make_raw_client(remote)
}

/// The endpoint a client of [`make_raw_client`] or [`make_raw_client_with_endpoint`] connects to,
/// to describe its failed requests with.
pub fn raw_client_endpoint(
    remote: &Remote,
    client: &Client,
    target_endpoint: Option<&str>,
) -> Result<Endpoint, Error> {
    Ok(endpoint(
        client,
        find_node(remote, target_endpoint)?,
        Fingerprint::Stored,
    ))
}

/// Return the configured endpoint hostnames of `remote` in the order a single-endpoint call should
/// try them: the reachable endpoint mapped to `preferred_node` first, then other reachable
/// endpoints, and finally unreachable endpoints as a fallback.
fn ordered_endpoints(remote: &Remote, preferred_node: Option<&str>) -> Result<Vec<String>, Error> {
    if remote.nodes.is_empty() {
        bail!("no nodes configured for remote");
    }

    let cache = crate::remote_cache::RemoteMappingCache::get();
    let preferred_host = preferred_node
        .and_then(|node| reachable_endpoint_of_node(&remote.id, node))
        .filter(|host| remote.nodes.iter().any(|n| n.hostname == *host));

    let mut reachable = Vec::with_capacity(remote.nodes.len());
    let mut unreachable = Vec::new();

    if let Some(host) = preferred_host {
        reachable.push(host);
    }

    for node in &remote.nodes {
        if reachable.iter().any(|h| h == &node.hostname)
            || unreachable.iter().any(|h| h == &node.hostname)
        {
            continue;
        }
        if cache.host_is_reachable(&remote.id, &node.hostname) {
            reachable.push(node.hostname.clone());
        } else {
            unreachable.push(node.hostname.clone());
        }
    }

    reachable.extend(unreachable);
    Ok(reachable)
}

async fn try_single_endpoint<C, T, FMake, FCall, Fut>(
    remote: &Remote,
    preferred_node: Option<&str>,
    mut make_client: FMake,
    mut call: FCall,
) -> Result<(T, String), Error>
where
    FMake: FnMut(&str) -> Result<C, Error>,
    FCall: FnMut(C) -> Fut,
    Fut: Future<Output = Result<T, proxmox_client::Error>>,
{
    ensure_remote_enabled(remote)?;
    let endpoints = ordered_endpoints(remote, preferred_node)?;

    let mut last_err = None;
    for hostname in endpoints {
        let client = make_client(&hostname)?;
        let was_reachable =
            crate::remote_cache::RemoteMappingCache::get().host_is_reachable(&remote.id, &hostname);
        match call(client).await {
            Ok(res) => {
                if !was_reachable {
                    set_host_reachability(&remote.id, &hostname, ConnectionState::Reachable);
                }
                return Ok((res, hostname));
            }
            Err(err) => {
                if remote_error::classify(&err).is_unreachable() {
                    let reason = remote_error::describe(&err);
                    set_host_reachability(
                        &remote.id,
                        &hostname,
                        ConnectionState::Unreachable(reason),
                    );
                }
                if matches!(err, proxmox_client::Error::Connect(_)) {
                    log::warn!(
                        "endpoint '{hostname}' of remote '{}' failed to connect, trying another \
                         endpoint - {}",
                        remote.id,
                        remote_error::describe(&err),
                    );
                    last_err = Some(err);
                    continue;
                }
                return Err(err.into());
            }
        }
    }

    Err(last_err
        .map(Error::from)
        .unwrap_or_else(|| format_err!("no nodes configured for remote")))
}

/// Run a PVE request pinned to a single endpoint and return both its result and the endpoint's
/// configured hostname, so follow-up calls like a console websocket upgrade reach the same node.
///
/// Prefers `preferred_node` when reachable, then other reachable endpoints, failing over only on
/// connection errors where the request never reached the server.
pub(crate) async fn call_pve_single_endpoint<T, F, Fut>(
    remote: &Remote,
    preferred_node: Option<&str>,
    guard: impl Fn() -> Result<proxmox_product_config::ApiLockGuard, Error>,
    call: F,
) -> Result<(T, String), Error>
where
    F: FnMut(Arc<PveClient>) -> Fut,
    Fut: Future<Output = Result<T, proxmox_client::Error>>,
{
    try_single_endpoint(
        remote,
        preferred_node,
        |hostname| {
            let _guard = guard()?;
            make_pve_client_with_endpoint(remote, Some(hostname))
        },
        call,
    )
    .await
}

/// Run a PBS request pinned to a single endpoint and return both its result and the endpoint's
/// configured hostname, failing over only on connection errors where the request never reached the
/// server.
pub(crate) async fn call_pbs_single_endpoint<T, F, Fut>(
    remote: &Remote,
    guard: impl Fn() -> Result<proxmox_product_config::ApiLockGuard, Error>,
    call: F,
) -> Result<(T, String), Error>
where
    F: FnMut(PbsClient<RequestTimeoutClient<Client>>) -> Fut,
    Fut: Future<Output = Result<T, proxmox_client::Error>>,
{
    try_single_endpoint(
        remote,
        None,
        |hostname| {
            let _guard = guard()?;
            let client = connect(remote, Some(hostname))?;
            let endpoint = endpoint(
                &client,
                find_node(remote, Some(hostname))?,
                Fingerprint::Stored,
            );
            Ok(PbsClient(RequestTimeoutClient { client, endpoint }))
        },
        call,
    )
    .await
}

/// Create a client for a PVE remote that is being onboarded.
///
/// Onboarding is bounded as a whole by [`ONBOARDING_TIMEOUT`], so these requests skip the regular
/// 60-second request timeout, which would cut them off before that deadline.
pub fn make_onboarding_pve_client(remote: &Remote) -> Result<Arc<PveClient>, Error> {
    Ok(Arc::new(PveClientImpl(*make_unchecked_raw_client(remote)?)))
}

/// Create a client for a PBS remote that is being onboarded.
///
/// See [`make_onboarding_pve_client`] for why onboarding avoids the regular client.
pub fn make_onboarding_pbs_client(remote: &Remote) -> Result<Box<PbsClient<Client>>, Error> {
    Ok(Box::new(PbsClient(*make_unchecked_raw_client(remote)?)))
}

/// Create a new API client for PVE remotes.
///
/// In case the remote has a user configured (instead of an API token), it will connect and get a
/// ticket, so that further connections are properly authenticated. Otherwise it behaves
/// identically as [`make_pve_client`].
///
/// This is intended for API calls that accept a user in addition to tokens.
///
/// Note: currently does not support two factor authentication.
pub async fn make_pve_client_and_login(remote: &Remote) -> Result<Arc<PveClient>, Error> {
    context::pdm_application()
        .client_factory()
        .make_pve_client_and_login(remote)
        .await
}

/// Create a new API client for PBS remotes.
///
/// In case the remote has a user configured (instead of an API token), it will connect and get a
/// ticket, so that further connections are properly authenticated. Otherwise it behaves
/// identically as [`make_pbs_client`].
///
/// This is intended for API calls that accept a user in addition to tokens.
///
/// Note: currently does not support two factor authentication.
pub async fn make_pbs_client_and_login(remote: &Remote) -> Result<Box<PbsClient<Client>>, Error> {
    context::pdm_application()
        .client_factory()
        .make_pbs_client_and_login(remote)
        .await
}

const REQUEST_TIMEOUT_SECS: u64 = 60;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(REQUEST_TIMEOUT_SECS);

fn request_timeout_error(endpoint: &Endpoint) -> proxmox_client::Error {
    endpoint.timeout_error(REQUEST_TIMEOUT_SECS)
}

/// Limit each wait for body data, not counting time the consumer spends on the previous chunk.
fn with_body_idle_timeout(
    mut response: HttpApiResponseStream<proxmox_http::Body>,
    timeout: Duration,
) -> HttpApiResponseStream<proxmox_http::Body> {
    response.body = response.body.map(|body| {
        proxmox_http::Body::wrap_stream(futures::stream::try_unfold(
            body.into_data_stream(),
            move |mut body| async move {
                match tokio::time::timeout(timeout, body.next()).await {
                    Ok(Some(Ok(data))) => Ok(Some((data, body))),
                    Ok(Some(Err(err))) => Err(err),
                    Ok(None) => Ok(None),
                    Err(_) => Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out waiting for remote response body data",
                    )
                    .into()),
                }
            },
        ))
    });
    response
}

/// Adds request and streamed-body idle timeouts to one client without failover or retries.
pub(crate) struct RequestTimeoutClient<C> {
    client: C,
    endpoint: Endpoint,
}

impl<C> HttpApiClient for RequestTimeoutClient<C>
where
    C: HttpApiClient<Body = proxmox_http::Body> + Sync,
    for<'a> C::ResponseFuture<'a>: Send,
    for<'a> C::ResponseStreamFuture<'a>: Send,
{
    type ResponseFuture<'a>
        = Pin<Box<dyn Future<Output = Result<HttpApiResponse, proxmox_client::Error>> + Send + 'a>>
    where
        Self: 'a;

    type Body = C::Body;

    type ResponseStreamFuture<'a>
        = Pin<
        Box<
            dyn Future<Output = Result<HttpApiResponseStream<Self::Body>, proxmox_client::Error>>
                + Send
                + 'a,
        >,
    >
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
        let request = self.client.request(method, path_and_query, params);
        let timeout = REQUEST_TIMEOUT;
        Box::pin(async move {
            match tokio::time::timeout(timeout, request).await {
                Ok(result) => {
                    result.map_err(|err| self.endpoint.annotate(err, Some(path_and_query)))
                }
                Err(_) => Err(request_timeout_error(&self.endpoint)),
            }
        })
    }

    fn streaming_request<'a, T>(
        &'a self,
        method: Method,
        path_and_query: &'a str,
        params: Option<T>,
    ) -> Self::ResponseStreamFuture<'a>
    where
        T: Serialize + 'a,
    {
        let request = self
            .client
            .streaming_request(method, path_and_query, params);
        let timeout = REQUEST_TIMEOUT;
        Box::pin(async move {
            match tokio::time::timeout(timeout, request).await {
                Ok(result) => result
                    .map(|response| with_body_idle_timeout(response, timeout))
                    .map_err(|err| self.endpoint.annotate(err, Some(path_and_query))),
                Err(_) => Err(request_timeout_error(&self.endpoint)),
            }
        })
    }
}

fn make_single_endpoint_pve_client<C>(client: C, endpoint: Endpoint) -> Arc<PveClient>
where
    C: HttpApiClient<Body = proxmox_http::Body> + Send + Sync + 'static,
    for<'a> C::ResponseFuture<'a>: Send,
    for<'a> C::ResponseStreamFuture<'a>: Send,
{
    Arc::new(PveClientImpl(RequestTimeoutClient { client, endpoint }))
}

/// In order to allow the [`MultiClient`] to check the cached reachability state of a client, we
/// need to know which remote it belongs to, so store the metadata alongside the actual `Client`
/// struct.
struct MultiClientEntry {
    client: Arc<Client>,
    hostname: String,
    endpoint: Endpoint,
}

/// This is another wrapper around the actual HTTP client responsible for dealing with connection
/// problems: if we cannot reach a node of a cluster, this will attempt to retry a request on
/// another node.
///
/// The 60-second request timeout applies to each endpoint attempt separately. Until failed
/// endpoints enter their back-off, one request can take up to one timeout per endpoint, plus one
/// more when the first endpoint is retried after a connection error. For streamed responses, the
/// timeout limits each wait for body data rather than the whole transfer. Body errors are returned
/// to the consumer without failover or retries.
///
/// # Possible improvements
///
/// - For `GET` requests we could also start a 2nd request after a shorter time out (eg. 10s).
pub struct MultiClient {
    state: StdMutex<MultiClientState>,
    remote: String,
}

impl MultiClient {
    fn new(remote: String, entries: Vec<MultiClientEntry>) -> Self {
        Self {
            state: StdMutex::new(MultiClientState::new(remote.clone(), entries)),
            remote,
        }
    }

    fn for_each_client<F>(&self, func: F)
    where
        F: Fn(&Arc<Client>),
    {
        for entry in &self.state.lock().unwrap().entries {
            func(&entry.client);
        }
    }
}

/// Keeps track of which client (iow. which specific node of a remote) we're supposed to be using
/// right now.
struct MultiClientState {
    /// The current index *not* modulo the client count.
    current: usize,
    remote: String,
    entries: Vec<MultiClientEntry>,
}

impl MultiClientState {
    fn new(remote: String, entries: Vec<MultiClientEntry>) -> Self {
        let mut this = Self {
            current: 0,
            remote,
            entries,
        };
        this.skip_unreachable();
        this
    }

    /// Moving to the next entry must wrap.
    fn next(&mut self) {
        self.current = self.current.wrapping_add(1);
    }

    /// Skip ahead as long as we're pointing to an unreachable.
    fn skip_unreachable(&mut self) {
        let cache = crate::remote_cache::RemoteMappingCache::get();
        // loop at most as many times as we have entries...
        for _ in 0..self.entries.len() {
            let entry = self.get_entry();
            if !cache.host_is_reachable(&self.remote, &entry.hostname) {
                log::warn!(
                    "skipping host {} as it is still marked unreachable",
                    entry.hostname
                );
                self.next();
            } else {
                return;
            }
        }
    }

    /// Get `current` as an *index* (i.e. modulo `entries.len()`).
    fn index(&self) -> usize {
        self.current % self.entries.len()
    }

    /// Get the current entry.
    fn get_entry(&self) -> &MultiClientEntry {
        &self.entries[self.index()]
    }

    /// Get the current entry and its index.
    fn get(&self) -> (&MultiClientEntry, usize) {
        let index = self.index();
        (&self.entries[index], self.current)
    }

    /// Get a client at a specific point (which still needs to be converted to an index).
    fn get_at(&self, at: usize) -> &MultiClientEntry {
        &self.entries[at % self.entries.len()]
    }

    /// Check if we already tried all clients since a specific starting index.
    ///
    /// When an API request is made we loop through the possible clients.
    /// Since multiple requests might be running simultaneously, it's possible that multiple tasks
    /// mark the same *or* *multiple* clients as failed already.
    ///
    /// We don't want to try clients which we know are currently non-functional, so a
    /// request-retry-loop will fail as soon as the same *number* of clients since its starting
    /// point were marked as faulty without retrying them all.
    fn tried_all_since(&self, start: usize) -> bool {
        self.tried_clients(start) >= self.entries.len()
    }

    /// We store the current index continuously without wrapping it modulo the client count (and
    /// only do that when indexing the `entries` array), so that we can easily check if "all
    /// currently running tasks taken together" have already tried all clients by comparing our
    /// starting point to the current index.
    fn tried_clients(&self, start: usize) -> usize {
        self.current.wrapping_sub(start)
    }
}

struct TryClient {
    client: Arc<Client>,
    reachable: bool,
    hostname: String,
    endpoint: Endpoint,
}

impl TryClient {
    fn reachable(entry: &MultiClientEntry) -> Self {
        log::trace!("trying reachable client for host {:?}", entry.hostname);
        Self {
            client: Arc::clone(&entry.client),
            hostname: entry.hostname.clone(),
            endpoint: entry.endpoint.clone(),
            reachable: true,
        }
    }

    fn unreachable(entry: &MultiClientEntry) -> Self {
        log::trace!(
            "trying previously unreachable client for host {:?}",
            entry.hostname
        );
        Self {
            client: Arc::clone(&entry.client),
            hostname: entry.hostname.clone(),
            endpoint: entry.endpoint.clone(),
            reachable: false,
        }
    }
}

/// Build a [`TryClient`] for `entry`, labeled reachable per the cached state.
///
/// Consulting the cache lets a success clear a stale unreachable flag even on single-node remotes
/// (all PBS remotes, standalone PVE nodes) where `skip_unreachable` cannot rotate away.
fn try_client_for_entry(remote: &str, entry: &MultiClientEntry) -> TryClient {
    if crate::remote_cache::RemoteMappingCache::get().host_is_reachable(remote, &entry.hostname) {
        TryClient::reachable(entry)
    } else {
        TryClient::unreachable(entry)
    }
}

impl MultiClient {
    /// This is the client usage strategy.
    ///
    /// This is basically a "generator" for clients to try.
    ///
    /// We share the "state" with other tasks. When a client fails, it should be "marked" as failed
    /// so that the state "rotates" through the clients.
    /// We might be skipping clients if other tasks already tried "more" clients, but that's fine,
    /// since there's no point in trying the same remote twice simultaneously if it is currently
    /// offline...
    fn try_clients(&self) -> impl Iterator<Item = TryClient> + '_ {
        let mut start_current = None;
        let state = &self.state;

        let mut unreachable_clients = Vec::new();
        let mut try_unreachable = None::<std::vec::IntoIter<_>>;

        std::iter::from_fn(move || {
            let _enter = tracing::span!(tracing::Level::TRACE, "multi_client_iterator").entered();

            let mut state = state.lock().unwrap();

            if let Some(ref mut try_unreachable) = try_unreachable {
                return Some(TryClient::unreachable(
                    state.get_at(try_unreachable.next()?),
                ));
            }

            match start_current {
                None => {
                    // first attempt, just use the current client and remember the starting index
                    let (client, index) = state.get();
                    start_current = Some((index, index));
                    log::trace!("trying client {index}");
                    Some(try_client_for_entry(&state.remote, client))
                }
                Some((start, current)) => {
                    // If our last request failed, the retry-loop asks for another client, it marked
                    // the one we just used as failed and we check if all clients have gone through
                    // a retry loop...
                    if state.current == current {
                        state.next();
                        state.skip_unreachable();
                    }

                    if state.tried_all_since(start) {
                        // This iterator (and therefore this retry-loop) has tried all clients.
                        // Give up.
                        try_unreachable =
                            Some(std::mem::take(&mut unreachable_clients).into_iter());
                        return Some(TryClient::unreachable(
                            state.get_at(try_unreachable.as_mut()?.next()?),
                        ));
                    }
                    // finally just get the new current client and update `current`
                    let (client, new_current) = state.get();
                    start_current = Some((start, new_current));

                    // remember all the clients we skipped:
                    let mut at = current + 1;
                    while at != new_current {
                        log::trace!("(remembering unreachable client {at})");
                        unreachable_clients.push(at);
                        at = at.wrapping_add(1);
                    }
                    log::trace!("trying client {new_current}");
                    Some(try_client_for_entry(&state.remote, client))
                }
            }
        })
        .fuse()
    }
}

// doing this via a generic method is currently tedious as it requires an extra helper trait to
// declare the flow of the lifetime in the `self.request` vs `self.streaming_request` function from
// its input to its generic output future... and then you run into borrow-checker limitations...
macro_rules! try_request {
    ($self:expr, $method:expr, $path_and_query:expr, $params:expr, $how:ident) => {{
        let params = $params.map(serde_json::to_value);
        Box::pin(async move {
            // check if we're still in the back-off time frame of the remote
            {
                let cache = crate::remote_cache::RemoteMappingCache::get();
                if let Some((back_off_time, last_error)) =
                    cache.remote_time_to_next_try(&$self.remote, epoch_i64())
                {
                    if back_off_time > 0 {
                        log::debug!(
                            "wanted to retry '{}' but still {}s until retry time",
                            $self.remote,
                            back_off_time
                        );
                        return Err(remote_error::unreachable_error(&last_error));
                    }
                }
            }

            let params = params
                .transpose()
                .map_err(|err| proxmox_client::Error::Anyhow(err.into()))?;

            let mut last_err: Option<proxmox_client::Error> = None;
            // the endpoint that timed out last
            let mut timed_out: Option<Endpoint> = None;
            // why the last endpoint that was skipped for its back-off failed before
            let mut backed_off: Option<String> = None;
            // remember the first endpoint to retry once at the end if it only failed to connect
            let mut connect_retry = None;
            let mut first = true;
            // If a call fails here, we have to mark the host as faulty.
            for TryClient {
                client,
                hostname,
                reachable,
                endpoint,
            } in $self.try_clients()
            {
                // check if we're still in the back-off time frame of the host
                {
                    let cache = crate::remote_cache::RemoteMappingCache::get();
                    if let Some((back_off_time, last_error)) =
                        cache.host_time_to_next_try(&$self.remote, &hostname, epoch_i64())
                    {
                        if back_off_time > 0 {
                            log::debug!(
                                "wanted to retry '{}' - '{}', but still {}s until retry time",
                                $self.remote,
                                hostname,
                                back_off_time
                            );
                            backed_off = Some(last_error);
                            continue;
                        }
                    }
                }

                if let Some(err) = last_err.take() {
                    let path = $path_and_query;
                    log::error!(
                        "client error on request {path}, trying another remote - {}",
                        remote_error::describe(&err)
                    );
                }
                if timed_out.take().is_some() {
                    let path = $path_and_query;
                    log::error!("client timed out on request {path}, trying another remote");
                }

                let request = client.$how($method.clone(), $path_and_query, params.as_ref());
                let result = tokio::time::timeout(REQUEST_TIMEOUT, request)
                    .await
                    .map(|result| {
                        result.map_err(|err| endpoint.annotate(err, Some($path_and_query)))
                    });
                match result {
                    // Connection error: the request never reached the server, so failing over to
                    // another node is safe for any method. Remember the first endpoint for retry.
                    Ok(Err(err @ proxmox_client::Error::Connect(_))) => {
                        if first {
                            connect_retry =
                                Some((Arc::clone(&client), hostname.clone(), endpoint.clone()));
                        }
                        last_err = Some(err);
                    }
                    // Post-connect error: the server may already have processed the request, so
                    // only fail over for idempotent methods; otherwise surface it right away.
                    Ok(Err(err @ proxmox_client::Error::Client(_))) => {
                        if $method.is_idempotent() {
                            last_err = Some(err);
                        } else {
                            return Err(err);
                        }
                    }
                    Ok(result) => {
                        if !reachable {
                            log::info!("marking {hostname:?} as reachable again");
                            set_host_reachability(
                                &$self.remote,
                                &hostname,
                                ConnectionState::Reachable,
                            );
                        }
                        return result;
                    }
                    // A timeout cannot tell whether the request reached the server, so like a
                    // post-connect error it only fails over for idempotent methods, see below.
                    Err(_) => {
                        timed_out = Some(endpoint.clone());
                    }
                }
                first = false;

                // if this client was not able to reach the remote, mark the current hostname as
                // unreachable
                let err = match (&timed_out, last_err.as_ref()) {
                    (Some(endpoint), _) => {
                        Some(remote_error::describe(&request_timeout_error(endpoint)))
                    }
                    (None, Some(err)) => Some(remote_error::describe(err)),
                    (None, None) => None,
                };
                if let Some(err) = err {
                    log::debug!(
                        "could not reach host '{}' on remote '{}', marking as unreachable",
                        hostname,
                        $self.remote
                    );
                    set_host_reachability(
                        &$self.remote,
                        &hostname,
                        ConnectionState::Unreachable(err),
                    );
                }

                // The host stays marked as unreachable, so a repeated request goes elsewhere.
                if let Some(endpoint) = timed_out.as_ref().filter(|_| !$method.is_idempotent()) {
                    let path = $path_and_query;
                    log::error!("client timed out on request {path}, not retrying it elsewhere");
                    return Err(request_timeout_error(endpoint));
                }
            }

            // best-effort: give the first endpoint one more try after all others, but only on a
            // connect failure (the request never reached the server, so repeating is safe)
            if let Some((client, hostname, endpoint)) = connect_retry {
                let path = $path_and_query;
                log::warn!("all endpoints failed, retrying {hostname:?} once - {path}");
                let request = client.$how($method.clone(), $path_and_query, params.as_ref());
                let Ok(result) = tokio::time::timeout(REQUEST_TIMEOUT, request).await else {
                    // it may have reached the server this time, unlike the failure before
                    log::error!("client timed out on request {path}, giving up");
                    return Err(request_timeout_error(&endpoint));
                };
                let result = result.map_err(|err| endpoint.annotate(err, Some(path)));
                if result.is_ok() {
                    set_host_reachability(&$self.remote, &hostname, ConnectionState::Reachable);
                }
                return result;
            }

            if let Some(err) = last_err {
                let path = $path_and_query;
                log::error!(
                    "client error on request {path}, giving up - {}",
                    remote_error::describe(&err)
                );
                Err(err)
            } else if let Some(endpoint) = timed_out {
                let path = $path_and_query;
                log::error!("client timed out on request {path}, no remotes reachable, giving up");
                Err(request_timeout_error(&endpoint))
            } else if let Some(reason) = backed_off {
                // other requests put every endpoint into its back-off after the check of the
                // remote above
                Err(remote_error::unreachable_error(&reason))
            } else {
                let path = $path_and_query;
                log::error!("Unknown client error out on request {path}");
                Err(proxmox_client::Error::Other(
                    "failed to perform API request: unknown error",
                ))
            }
        })
    }};
}

impl HttpApiClient for MultiClient {
    type ResponseFuture<'a> =
        Pin<Box<dyn Future<Output = Result<HttpApiResponse, proxmox_client::Error>> + Send + 'a>>;

    type ResponseStreamFuture<'a> = Pin<
        Box<
            dyn Future<Output = Result<HttpApiResponseStream<Self::Body>, proxmox_client::Error>>
                + Send
                + 'a,
        >,
    >;
    type Body = proxmox_http::Body;

    fn request<'a, T>(
        &'a self,
        method: Method,
        path_and_query: &'a str,
        params: Option<T>,
    ) -> Self::ResponseFuture<'a>
    where
        T: Serialize + 'a,
    {
        try_request! { self, method, path_and_query, params, request }
    }

    fn streaming_request<'a, T>(
        &'a self,
        method: Method,
        path_and_query: &'a str,
        params: Option<T>,
    ) -> Self::ResponseStreamFuture<'a>
    where
        T: Serialize + 'a,
    {
        let request = try_request! { self, method, path_and_query, params, streaming_request };
        Box::pin(async move {
            request
                .await
                .map(|response| with_body_idle_timeout(response, REQUEST_TIMEOUT))
        })
    }
}

/// Checks TLS connection to the given remote
///
/// Returns `Ok(TlsProbeOutcome::TrustedCertificate)` if connecting with the given parameters works
/// Returns `Ok(TlsProbeOutcome::UntrustedCertificate)` if no fingerprint was given and some certificate could not be validated
/// Returns `Err(err)` if some other error occurred
///
/// # Example
///
/// ```
/// use server::connection::probe_tls_connection;
/// use pdm_api_types::remotes::{RemoteType, TlsProbeOutcome};
///
/// # async fn function() {
/// let result = probe_tls_connection(RemoteType::Pve, "192.168.2.100".to_string(), None).await;
/// match result {
///     Ok(TlsProbeOutcome::TrustedCertificate) => { /* everything ok */ },
///     Ok(TlsProbeOutcome::UntrustedCertificate(cert)) => { /* do something with cert */ },
///     Err(err) => { /* do something with error */ },
/// }
/// # }
/// ```
pub async fn probe_tls_connection(
    remote_type: RemoteType,
    hostname: String,
    fingerprint: Option<String>,
) -> Result<TlsProbeOutcome, Error> {
    let host_port: Authority = hostname.parse()?;

    let uri: http::uri::Uri = format!(
        "https://{}:{}",
        host_port.host(),
        host_port.port_u16().unwrap_or(remote_type.default_port())
    )
    .parse()?;

    // to save the invalid cert we find
    let invalid_cert = Arc::new(StdMutex::new(None));

    let options = if let Some(fp) = &fingerprint {
        TlsOptions::parse_fingerprint(fp)?
    } else {
        TlsOptions::Callback(Box::new({
            let invalid_cert = invalid_cert.clone();
            move |valid: bool, chain: &mut X509StoreContextRef| {
                if let Some(cert) = chain.current_cert() {
                    if !valid {
                        let cert = cert
                            .to_pem()
                            .map_err(Error::from)
                            .and_then(|pem| CertificateInfo::from_pem("", &pem));
                        *invalid_cert.lock().unwrap() = Some(cert);
                    }
                }
                true
            }
        }))
    };
    let client = proxmox_client::Client::with_options(uri, options, Default::default())?;

    // set fake auth info. we don't need any, but the proxmox client will return unauthenticated if
    // none is set.
    client.set_authentication(proxmox_client::Token {
        userid: "".to_string(),
        value: "".to_string(),
        prefix: "".to_string(),
        perl_compat: false,
    });

    let authority = match client.api_url().authority() {
        Some(authority) => authority.to_string(),
        None => hostname,
    };
    let endpoint = Endpoint::new(authority, Fingerprint::Given(fingerprint.is_some()));
    // Any answer means that the handshake succeeded, which is all this checks. Proxmox VE and
    // Proxmox Backup Server answer with their web interface, but a proxy in front may not.
    match client.request(Method::GET, "/", None::<()>).await {
        Ok(_) | Err(proxmox_client::Error::Api(..) | proxmox_client::Error::Unauthorized) => {}
        Err(err) => return Err(endpoint.annotate(err, None).into()),
    }

    let cert = invalid_cert.lock().unwrap().take();
    let outcome = if let Some(cert) = cert {
        TlsProbeOutcome::UntrustedCertificate(cert?)
    } else {
        TlsProbeOutcome::TrustedCertificate
    };
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::future::{Pending, Ready};
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use anyhow::Error;
    use futures::channel::mpsc;
    use http::Method;
    use http_body_util::BodyExt;
    use openssl::asn1::Asn1Time;
    use openssl::bn::BigNum;
    use openssl::ec::{EcGroup, EcKey};
    use openssl::hash::MessageDigest;
    use openssl::nid::Nid;
    use openssl::pkey::{PKey, Private};
    use openssl::ssl::{SslAcceptor, SslMethod};
    use openssl::x509::extension::{BasicConstraints, SubjectAlternativeName};
    use openssl::x509::{X509, X509NameBuilder};
    use proxmox_client::{
        Error as ClientError, HttpApiClient, HttpApiResponse, HttpApiResponseStream,
    };
    use proxmox_router::HttpError;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Notify;

    use pdm_api_types::remotes::{Remote, RemoteType, TlsProbeOutcome};

    use super::{
        ClientFactory, DefaultClientFactory, MultiClient, MultiClientEntry, ONBOARDING_TIMEOUT,
        RequestTimeoutClient, make_raw_client, make_single_endpoint_pve_client, ordered_endpoints,
        prepare_connect_client, probe_tls_connection, raw_client_endpoint, run_remote_operation,
        try_single_endpoint,
    };
    use crate::remote_error::{Endpoint, Fingerprint};

    #[test]
    fn regular_clients_refuse_disabled_remote_before_client_setup() {
        let remote = Remote {
            id: "site-a".into(),
            ty: RemoteType::Pve,
            nodes: Vec::new(),
            authid: "admin@test!token".parse().unwrap(),
            token: "-".into(),
            web_url: None,
            folder: None,
            disable: Some(true),
        };
        let factory = DefaultClientFactory;
        for err in [
            factory.make_pve_client(&remote).err(),
            factory
                .make_pve_client_with_endpoint(&remote, Some("missing"))
                .err(),
            factory
                .make_pbs_client(&Remote {
                    ty: RemoteType::Pbs,
                    ..remote.clone()
                })
                .err(),
            make_raw_client(&remote).err(),
        ] {
            let err = err.unwrap().downcast::<HttpError>().unwrap();
            assert_eq!(err.code, http::StatusCode::FORBIDDEN);
            assert_eq!(err.message, "remote 'site-a' is disabled");
        }
    }

    #[derive(Debug)]
    struct CompletedError;

    impl fmt::Display for CompletedError {
        fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("completed error")
        }
    }

    impl std::error::Error for CompletedError {}

    struct PendingClient;

    impl HttpApiClient for PendingClient {
        type ResponseFuture<'a> = Pending<Result<HttpApiResponse, ClientError>>;
        type Body = proxmox_http::Body;
        type ResponseStreamFuture<'a> =
            Pending<Result<HttpApiResponseStream<Self::Body>, ClientError>>;

        fn request<'a, T>(
            &'a self,
            _method: Method,
            _path_and_query: &'a str,
            _params: Option<T>,
        ) -> Self::ResponseFuture<'a>
        where
            T: serde::Serialize + 'a,
        {
            std::future::pending()
        }

        fn streaming_request<'a, T>(
            &'a self,
            _method: Method,
            _path_and_query: &'a str,
            _params: Option<T>,
        ) -> Self::ResponseStreamFuture<'a>
        where
            T: serde::Serialize + 'a,
        {
            std::future::pending()
        }
    }

    struct CompletedErrorClient;

    impl HttpApiClient for CompletedErrorClient {
        type ResponseFuture<'a> = Ready<Result<HttpApiResponse, ClientError>>;
        type Body = proxmox_http::Body;
        type ResponseStreamFuture<'a> =
            Ready<Result<HttpApiResponseStream<Self::Body>, ClientError>>;

        fn request<'a, T>(
            &'a self,
            _method: Method,
            _path_and_query: &'a str,
            _params: Option<T>,
        ) -> Self::ResponseFuture<'a>
        where
            T: serde::Serialize + 'a,
        {
            std::future::ready(Err(ClientError::Client(Box::new(CompletedError))))
        }

        fn streaming_request<'a, T>(
            &'a self,
            _method: Method,
            _path_and_query: &'a str,
            _params: Option<T>,
        ) -> Self::ResponseStreamFuture<'a>
        where
            T: serde::Serialize + 'a,
        {
            std::future::ready(Err(ClientError::Client(Box::new(CompletedError))))
        }
    }

    struct BodyClient(Mutex<Option<proxmox_http::Body>>);

    impl HttpApiClient for BodyClient {
        type ResponseFuture<'a> = Pending<Result<HttpApiResponse, ClientError>>;
        type Body = proxmox_http::Body;
        type ResponseStreamFuture<'a> =
            Ready<Result<HttpApiResponseStream<Self::Body>, ClientError>>;

        fn request<'a, T>(
            &'a self,
            _method: Method,
            _path: &'a str,
            _params: Option<T>,
        ) -> Self::ResponseFuture<'a>
        where
            T: serde::Serialize + 'a,
        {
            std::future::pending()
        }

        fn streaming_request<'a, T>(
            &'a self,
            _method: Method,
            _path: &'a str,
            _params: Option<T>,
        ) -> Self::ResponseStreamFuture<'a>
        where
            T: serde::Serialize + 'a,
        {
            std::future::ready(Ok(HttpApiResponseStream {
                status: 200,
                content_type: Some("application/json-seq".into()),
                body: self.0.lock().unwrap().take(),
            }))
        }
    }

    /// A local endpoint that records the request line of each request it reads. A silent one never
    /// answers and stands in for a node that stopped responding after it received a request.
    async fn endpoint(answer: bool) -> (SocketAddr, Arc<Mutex<Vec<String>>>, Arc<Notify>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::new(Notify::new());
        let (task_requests, task_received) = (Arc::clone(&requests), Arc::clone(&received));
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (requests, received) = (Arc::clone(&task_requests), Arc::clone(&task_received));
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buffer = [0; 1024];
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => head.extend_from_slice(&buffer[..read]),
                        }
                    }
                    let line = String::from_utf8_lossy(&head)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    requests.lock().unwrap().push(line);
                    received.notify_one();
                    if answer {
                        let _ = socket
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                                  Content-Length: 11\r\n\r\n{\"data\":{}}",
                            )
                            .await;
                    }
                    std::future::pending::<()>().await;
                });
            }
        });
        (address, requests, received)
    }

    fn endpoint_entry(address: SocketAddr) -> MultiClientEntry {
        let client = proxmox_client::Client::new(format!("http://{address}").parse().unwrap());
        client.set_authentication(proxmox_client::Token {
            userid: "root@pam!test".into(),
            value: "test".into(),
            prefix: "PVEAPIToken".into(),
            perl_compat: false,
        });
        MultiClientEntry {
            client: Arc::new(client),
            hostname: address.to_string(),
            endpoint: Endpoint::new(address.to_string(), Fingerprint::Unknown),
        }
    }

    #[tokio::test]
    async fn timed_out_requests_fail_over_only_if_idempotent() {
        let _cache = REACHABILITY_CACHE.lock().await;
        for (method, fails_over) in [(Method::GET, true), (Method::POST, false)] {
            let (silent, _, silent_received) = endpoint(false).await;
            let (answering, answered, _) = endpoint(true).await;
            let client = MultiClient::new(
                format!("timeout-failover-{silent}"),
                vec![endpoint_entry(silent), endpoint_entry(answering)],
            );

            let request = client.request(method.clone(), "/", None::<()>);
            tokio::pin!(request);
            tokio::select! {
                _ = &mut request => panic!("{method} finished before the first endpoint timed out"),
                _ = silent_received.notified() => {}
            }
            // The silent endpoint holds the request now, so let its time run out.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(61)).await;
            tokio::time::resume();

            let result = request.await;
            assert_eq!(result.is_ok(), fails_over, "{method}: {:?}", result.err());
            assert_eq!(
                answered.lock().unwrap().len(),
                usize::from(fails_over),
                "{method}"
            );
        }
    }

    #[tokio::test]
    async fn a_repeated_request_that_times_out_reports_the_timeout() {
        let _cache = REACHABILITY_CACHE.lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connected = Arc::new(Notify::new());
        let notify = Arc::clone(&connected);
        tokio::spawn(async move {
            // the first connection fails in the TLS handshake, the second one gets no answer
            drop(listener.accept().await.unwrap());
            let (_socket, _) = listener.accept().await.unwrap();
            notify.notify_one();
            std::future::pending::<()>().await;
        });
        let client = proxmox_client::Client::new(format!("https://{address}").parse().unwrap());
        client.set_authentication(proxmox_client::Token {
            userid: "root@pam!test".into(),
            value: "test".into(),
            prefix: "PVEAPIToken".into(),
            perl_compat: false,
        });
        let entry = MultiClientEntry {
            client: Arc::new(client),
            ..endpoint_entry(address)
        };
        let client = MultiClient::new(format!("repeated-timeout-{address}"), vec![entry]);

        let request = client.request(Method::POST, "/", None::<()>);
        tokio::pin!(request);
        tokio::select! {
            result = &mut request => panic!("finished before it was repeated: {:?}", result.err()),
            _ = connected.notified() => {}
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::time::resume();

        let error = request.await.err().unwrap();
        assert_eq!(
            error.to_string(),
            format!("'{address}' did not answer within 60 seconds")
        );
    }

    #[tokio::test]
    async fn multi_client_times_out_stalled_body_without_retrying() {
        let _cache = REACHABILITY_CACHE.lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n")
                .await
                .unwrap();
            // Keep both the body and listener open: a retry would wait for headers again.
            std::future::pending::<()>().await;
        });
        let client = proxmox_client::Client::new(format!("http://{address}").parse().unwrap());
        client.set_authentication(proxmox_client::Token {
            userid: "root@pam!test".into(),
            value: "test".into(),
            prefix: "PBSAPIToken".into(),
            perl_compat: false,
        });
        let client = MultiClient::new(
            format!("body-timeout-{address}"),
            vec![MultiClientEntry {
                client: Arc::new(client),
                hostname: address.to_string(),
                endpoint: Endpoint::new(address.to_string(), Fingerprint::Unknown),
            }],
        );
        let mut body = client
            .streaming_request(Method::GET, "/", None::<()>)
            .await
            .unwrap()
            .body
            .unwrap();
        assert_eq!(
            body.frame().await.unwrap().unwrap().into_data().unwrap(),
            "{}"
        );

        tokio::time::pause();
        let next = body.frame();
        tokio::pin!(next);
        assert!(futures::poll!(&mut next).is_pending());
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(futures::poll!(&mut next).is_pending());
        // Pausing after real I/O can leave a fractional millisecond before Tokio's next tick.
        tokio::time::advance(Duration::from_millis(1001)).await;
        let error = match futures::poll!(&mut next) {
            std::task::Poll::Ready(Some(Err(error))) => error,
            other => panic!("expected a body timeout without retrying, got {other:?}"),
        };
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::TimedOut,
        );
        assert!(body.frame().await.is_none());
        tokio::time::resume();
        server.abort();
        let _ = server.await;
    }

    #[tokio::test(start_paused = true)]
    async fn streamed_body_allows_slow_progress_and_consumer_pauses() {
        let (sender, receiver) = mpsc::unbounded::<Result<Vec<u8>, Error>>();
        let client = RequestTimeoutClient {
            client: BodyClient(Mutex::new(Some(proxmox_http::Body::wrap_stream(receiver)))),
            endpoint: test_endpoint(),
        };
        let mut body = client
            .streaming_request(Method::GET, "/", None::<()>)
            .await
            .unwrap()
            .body
            .unwrap();
        for byte in 0..3 {
            tokio::time::advance(Duration::from_secs(120)).await;
            let next = body.frame();
            tokio::pin!(next);
            assert!(futures::poll!(&mut next).is_pending());
            tokio::time::advance(Duration::from_secs(59)).await;
            sender.unbounded_send(Ok(vec![byte])).unwrap();
            assert_eq!(
                next.await.unwrap().unwrap().into_data().unwrap(),
                vec![byte]
            );
        }
        let next = body.frame();
        tokio::pin!(next);
        assert!(futures::poll!(&mut next).is_pending());
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(matches!(
            futures::poll!(&mut next),
            std::task::Poll::Ready(Some(Err(_)))
        ));
        assert!(sender.unbounded_send(Ok(vec![4])).is_err());
        assert!(body.frame().await.is_none());
    }

    #[tokio::test]
    async fn streamed_body_preserves_eof_errors_and_response_metadata() {
        for error in [None, Some(Error::new(CompletedError))] {
            let failed = error.is_some();
            let body = proxmox_http::Body::wrap_stream(futures::stream::iter(
                error.map(Err::<Vec<u8>, _>),
            ));
            let client = RequestTimeoutClient {
                client: BodyClient(Mutex::new(Some(body))),
                endpoint: test_endpoint(),
            };
            let response = client
                .streaming_request(Method::GET, "/", None::<()>)
                .await
                .unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(
                response.content_type.as_deref(),
                Some("application/json-seq")
            );
            let mut body = response.body.unwrap();
            if failed {
                assert!(
                    body.frame()
                        .await
                        .unwrap()
                        .unwrap_err()
                        .is::<CompletedError>()
                );
            }
            assert!(body.frame().await.is_none());
        }
    }

    fn assert_request_timeout(error: ClientError) {
        match error {
            ClientError::Client(_) => {
                assert_eq!(error.to_string(), "'test' did not answer within 60 seconds")
            }
            error => panic!("unexpected timeout error: {error}"),
        }
    }

    fn assert_completed_error(error: ClientError) {
        match error {
            ClientError::Client(error) => {
                assert_eq!(
                    error.to_string(),
                    "request to 'test' failed - completed error"
                );
                assert!(
                    std::error::Error::source(&*error)
                        .unwrap()
                        .is::<CompletedError>()
                );
            }
            error => panic!("completed error changed: {error}"),
        }
    }

    fn test_endpoint() -> Endpoint {
        Endpoint::new("test", Fingerprint::Unknown)
    }

    #[tokio::test(start_paused = true)]
    async fn single_endpoint_pve_client_times_out_after_sixty_seconds() {
        let timeout = Duration::from_secs(60);
        let client = make_single_endpoint_pve_client(PendingClient, test_endpoint());
        let request = client.cluster_status();
        tokio::pin!(request);

        assert!(futures::poll!(&mut request).is_pending());
        tokio::time::advance(timeout - Duration::from_secs(1)).await;
        assert!(futures::poll!(&mut request).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;

        let error = match request.await {
            Ok(_) => panic!("pending request unexpectedly succeeded"),
            Err(error) => error,
        };
        assert_request_timeout(error);
    }

    #[tokio::test(start_paused = true)]
    async fn single_client_times_out_streaming_headers_after_sixty_seconds() {
        let timeout = Duration::from_secs(60);
        let client = RequestTimeoutClient {
            client: PendingClient,
            endpoint: test_endpoint(),
        };
        let request = client.streaming_request(Method::GET, "/", None::<()>);
        tokio::pin!(request);

        assert!(futures::poll!(&mut request).is_pending());
        tokio::time::advance(timeout - Duration::from_secs(1)).await;
        assert!(futures::poll!(&mut request).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;

        let error = match request.await {
            Ok(_) => panic!("pending streaming request unexpectedly succeeded"),
            Err(error) => error,
        };
        assert_request_timeout(error);
    }

    #[tokio::test]
    async fn single_client_preserves_completed_errors() {
        let client = RequestTimeoutClient {
            client: CompletedErrorClient,
            endpoint: test_endpoint(),
        };

        let error = match client.request(Method::GET, "/", None::<()>).await {
            Ok(_) => panic!("completed request error unexpectedly succeeded"),
            Err(error) => error,
        };
        assert_completed_error(error);

        let error = match client.streaming_request(Method::GET, "/", None::<()>).await {
            Ok(_) => panic!("completed streaming error unexpectedly succeeded"),
            Err(error) => error,
        };
        assert_completed_error(error);
    }

    #[tokio::test]
    async fn remote_operation_tells_a_given_fingerprint() {
        let error = run_remote_operation("pbs.example.test", Fingerprint::Given(true), async {
            let tls = "Could not establish a TLS connection. OpenSSL Error: \
                error:0A000086:SSL routines::certificate verify failed::";
            Err::<(), _>(Error::new(ClientError::Connect(tls.into())))
        })
        .await
        .expect_err("failed request unexpectedly succeeded");

        assert_eq!(
            error.to_string(),
            "the certificate of 'pbs.example.test' does not match the given fingerprint"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn remote_operation_times_out_at_the_onboarding_limit() {
        let limit = ONBOARDING_TIMEOUT.as_secs();
        let request = run_remote_operation(
            "slow.example.test:8006",
            Fingerprint::Unknown,
            std::future::pending::<Result<(), Error>>(),
        );
        tokio::pin!(request);
        assert!(futures::poll!(&mut request).is_pending());
        tokio::time::advance(Duration::from_secs(limit - 1)).await;
        assert!(futures::poll!(&mut request).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;

        let error = request.await.unwrap_err().downcast::<HttpError>().unwrap();
        assert_eq!(error.code, http::StatusCode::GATEWAY_TIMEOUT);
        assert!(error.message.contains("slow.example.test:8006"));
        assert!(error.message.contains(&format!("{limit} seconds")));
    }

    #[tokio::test]
    async fn remote_operation_preserves_completed_errors() {
        let error =
            run_remote_operation("refused.example.test:8006", Fingerprint::Unknown, async {
                Err::<(), _>(Error::new(CompletedError))
            })
            .await
            .expect_err("completed error unexpectedly succeeded");

        assert!(error.is::<CompletedError>());
    }

    /// A certificate for `name`, valid for 127.0.0.1, signed by `issuer` or by its own key.
    fn certificate(
        name: &str,
        key: &PKey<Private>,
        issuer: Option<(&X509, &PKey<Private>)>,
    ) -> X509 {
        let mut subject = X509NameBuilder::new().unwrap();
        subject.append_entry_by_text("CN", name).unwrap();
        let subject = subject.build();

        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        let serial = BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap();
        cert.set_serial_number(&serial).unwrap();
        cert.set_subject_name(&subject).unwrap();
        cert.set_pubkey(key).unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        let (issuer_name, signing_key) = match issuer {
            Some((issuer, issuer_key)) => (issuer.subject_name(), issuer_key),
            None => (subject.as_ref(), key),
        };
        cert.set_issuer_name(issuer_name).unwrap();
        if issuer.is_none() {
            cert.append_extension(BasicConstraints::new().critical().ca().build().unwrap())
                .unwrap();
        } else {
            let san = SubjectAlternativeName::new()
                .ip("127.0.0.1")
                .build(&cert.x509v3_context(None, None))
                .unwrap();
            cert.append_extension(san).unwrap();
        }
        cert.sign(signing_key, MessageDigest::sha256()).unwrap();
        cert.build()
    }

    fn key() -> PKey<Private> {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap()
    }

    /// A local TLS endpoint that presents `cert` with the rest of its `chain` and answers one
    /// request with `answer`.
    fn tls_endpoint(
        cert: X509,
        chain: Vec<X509>,
        key: PKey<Private>,
        answer: &'static str,
    ) -> String {
        let mut acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        acceptor.set_private_key(&key).unwrap();
        acceptor.set_certificate(&cert).unwrap();
        for cert in chain {
            acceptor.add_extra_chain_cert(cert).unwrap();
        }
        let acceptor = acceptor.build();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let Ok(mut stream) = acceptor.accept(socket) else {
                return;
            };
            let mut head = Vec::new();
            let mut buffer = [0; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                match std::io::Read::read(&mut stream, &mut buffer) {
                    Ok(0) | Err(_) => return,
                    Ok(read) => head.extend_from_slice(&buffer[..read]),
                }
            }
            let _ = std::io::Write::write_all(&mut stream, answer.as_bytes());
        });
        address.to_string()
    }

    const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    #[tokio::test]
    async fn tls_probe_accepts_any_answer() {
        let (ca_key, host_key) = (key(), key());
        let ca = certificate("probe test CA", &ca_key, None);
        let host = certificate("probe test host", &host_key, Some((&ca, &ca_key)));

        // any answer to the request tells that the handshake succeeded, without a fingerprint and
        // with the one of the certificate that the probe offers
        for answer in [
            OK,
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
        ] {
            let serve = || tls_endpoint(host.clone(), vec![ca.clone()], host_key.clone(), answer);
            let offered = match probe_tls_connection(RemoteType::Pbs, serve(), None).await {
                Ok(TlsProbeOutcome::UntrustedCertificate(info)) => info.fingerprint,
                Ok(TlsProbeOutcome::TrustedCertificate) => panic!("untrusted CA accepted"),
                Err(err) => panic!("probe failed with {answer:?}: {err:#}"),
            };
            match probe_tls_connection(RemoteType::Pbs, serve(), offered).await {
                Ok(TlsProbeOutcome::TrustedCertificate) => (),
                Ok(TlsProbeOutcome::UntrustedCertificate(_)) => panic!("fingerprint not checked"),
                Err(err) => panic!("offered fingerprint rejected with {answer:?}: {err:#}"),
            }
        }
    }

    #[tokio::test]
    async fn remote_operation_describes_failed_requests() {
        let error = run_remote_operation("pbs.example.test", Fingerprint::Unknown, async {
            Err::<(), _>(Error::new(ClientError::Unauthorized).context("could not login"))
        })
        .await
        .expect_err("failed request unexpectedly succeeded")
        .downcast::<HttpError>()
        .unwrap();

        assert_eq!(error.code, http::StatusCode::BAD_GATEWAY);
        assert_eq!(
            error.message,
            "could not login: authentication failed - the remote rejected the credentials"
        );

        // only the deadline of the whole operation answers with 504
        let error = run_remote_operation("pbs.example.test", Fingerprint::Unknown, async {
            let endpoint = Endpoint::new("pbs.example.test:8007", Fingerprint::Unknown);
            Err::<(), _>(Error::new(endpoint.timeout_error(60)))
        })
        .await
        .expect_err("failed request unexpectedly succeeded")
        .downcast::<HttpError>()
        .unwrap();
        assert_eq!(error.code, http::StatusCode::BAD_GATEWAY);
        assert_eq!(
            error.message,
            "'pbs.example.test:8007' did not answer within 60 seconds"
        );
    }

    /// Tests keep the reachability cache in memory and without a real lock, so tests that change
    /// or check it must not run at the same time.
    static REACHABILITY_CACHE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn multi_node_remote(id: &str, hostnames: &[&str]) -> Remote {
        Remote {
            id: id.into(),
            ty: RemoteType::Pve,
            nodes: hostnames
                .iter()
                .map(|hostname| {
                    proxmox_schema::property_string::PropertyString::new(
                        pdm_api_types::remotes::NodeUrl {
                            hostname: (*hostname).into(),
                            fingerprint: None,
                        },
                    )
                })
                .collect(),
            authid: "admin@test!token".parse().unwrap(),
            token: "-".into(),
            web_url: None,
            folder: None,
            disable: None,
        }
    }

    #[test]
    fn ordered_endpoints_prefers_reachable_node_then_other_reachable_then_unreachable() {
        let _cache = REACHABILITY_CACHE.blocking_lock();
        use crate::remote_cache::{ConnectionState, HostInfo, RemoteMapping, RemoteMappingCache};

        let remote_id = "ordered-endpoints-test";
        let remote = multi_node_remote(remote_id, &["10.0.0.1", "10.0.0.2", "10.0.0.3"]);

        let mut cache = RemoteMappingCache::write().unwrap();
        let mut mapping = RemoteMapping::new(RemoteType::Pve);
        for host in ["10.0.0.1", "10.0.0.2", "10.0.0.3"] {
            mapping
                .hosts
                .insert(host.into(), HostInfo::new(host.into()));
        }
        mapping.set_node_name("10.0.0.1", Some("pve1".into()));
        mapping.set_node_name("10.0.0.2", Some("pve2".into()));
        mapping.set_node_name("10.0.0.3", Some("pve3".into()));
        cache.remotes.insert(remote_id.into(), mapping);
        cache.mark_host_reachable(
            remote_id,
            "10.0.0.1",
            ConnectionState::Unreachable("down".into()),
        );
        cache.save().unwrap();

        assert_eq!(
            ordered_endpoints(&remote, Some("pve3")).unwrap(),
            vec!["10.0.0.3", "10.0.0.2", "10.0.0.1"]
        );
        assert_eq!(
            ordered_endpoints(&remote, Some("pve1")).unwrap(),
            vec!["10.0.0.2", "10.0.0.3", "10.0.0.1"]
        );
        assert_eq!(
            ordered_endpoints(&remote, None).unwrap(),
            vec!["10.0.0.2", "10.0.0.3", "10.0.0.1"]
        );
    }

    #[tokio::test]
    async fn try_single_endpoint_fails_over_only_on_connect_error_and_returns_host() {
        let _cache = REACHABILITY_CACHE.lock().await;
        use crate::remote_cache::{HostInfo, RemoteMapping, RemoteMappingCache};

        let remote_id = "single-endpoint-failover-test";
        let remote = multi_node_remote(remote_id, &["10.0.1.1", "10.0.1.2"]);

        let mut cache = RemoteMappingCache::write().unwrap();
        let mut mapping = RemoteMapping::new(RemoteType::Pve);
        for host in ["10.0.1.1", "10.0.1.2"] {
            mapping
                .hosts
                .insert(host.into(), HostInfo::new(host.into()));
        }
        cache.remotes.insert(remote_id.into(), mapping);
        cache.save().unwrap();

        // Connect failure on the first endpoint falls over and reports the answering host.
        let mut attempted = Vec::new();
        let (ticket, host) = try_single_endpoint(
            &remote,
            None,
            |host| Ok(host.to_string()),
            |host| {
                attempted.push(host.clone());
                async move {
                    if host == "10.0.1.1" {
                        Err(ClientError::Connect(
                            "tcp connect error: Connection refused (os error 111)".into(),
                        ))
                    } else {
                        Ok("ticket-on-2")
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(ticket, "ticket-on-2");
        assert_eq!(host, "10.0.1.2");
        assert_eq!(attempted, vec!["10.0.1.1", "10.0.1.2"]);
        assert!(!RemoteMappingCache::get().host_is_reachable(remote_id, "10.0.1.1"));

        // API error on the reachable endpoint does not retry another endpoint.
        let mut attempted = Vec::new();
        let err = try_single_endpoint(
            &remote,
            None,
            |host| Ok(host.to_string()),
            |host| {
                attempted.push(host);
                async {
                    Err::<(), _>(ClientError::Api(
                        http::StatusCode::FORBIDDEN,
                        "Permission check failed".into(),
                    ))
                }
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Permission check failed"));
        assert_eq!(attempted, vec!["10.0.1.2"]);
        assert!(RemoteMappingCache::get().host_is_reachable(remote_id, "10.0.1.2"));

        // Post-connect error does not retry a non-idempotent proxy setup request.
        let mut attempted = Vec::new();
        let _ = try_single_endpoint(
            &remote,
            None,
            |host| Ok(host.to_string()),
            |host| {
                attempted.push(host);
                async { Err::<(), _>(ClientError::Client(Box::new(CompletedError))) }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(attempted, vec!["10.0.1.2"]);
    }

    #[test]
    fn raw_client_targets_requested_endpoint() {
        let remote = multi_node_remote("raw-endpoint-test", &["10.0.2.1", "10.0.2.2:8007"]);
        let (client, _) = prepare_connect_client(&remote, Some("10.0.2.2:8007")).unwrap();
        assert_eq!(client.api_url().to_string(), "https://10.0.2.2:8007/");
        let endpoint = raw_client_endpoint(&remote, &client, Some("10.0.2.2:8007")).unwrap();
        let err = endpoint.annotate(
            ClientError::Connect("tcp connect error: Connection refused (os error 111)".into()),
            None,
        );
        assert_eq!(
            crate::remote_error::describe(&err),
            "'10.0.2.2:8007' refused the connection"
        );
    }
}
