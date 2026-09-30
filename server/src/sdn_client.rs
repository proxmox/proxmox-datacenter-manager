use std::error::Error as StdError;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{self, bail};

use futures::{StreamExt, TryFutureExt, future::join_all, stream::FuturesUnordered};
use pdm_api_types::{RemoteUpid, remotes::Remote};
use pve_api_types::{
    CreateSdnLock, CreateVnet, CreateZone, PveUpid, ReleaseSdnLock, ReloadSdn, RollbackSdn,
    client::PveClient,
};

use crate::api::pve::{connect, get_remote};

/// Wrapper for [`PveClient`] for representing a locked SDN configuration.
///
/// It stores the client that has been locked, as well as the lock_token that is required for
/// making changes to the SDN configuration. It provides methods that proxy the respective SDN
/// endpoints, where it adds the lock_token when making the proxied calls.
pub struct LockedSdnClient {
    lock_token: String,
    client: Arc<dyn PveClient + Send + Sync>,
}

#[derive(Debug)]
pub enum LockedSdnClientError {
    Client(proxmox_client::Error),
    Other(anyhow::Error),
}

impl StdError for LockedSdnClientError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Client(cli) => Some(cli),
            Self::Other(_) => None, // anyhow is not a std error
        }
    }
}

impl std::fmt::Display for LockedSdnClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Client(err) => err.fmt(f),
            Self::Other(err) => err.fmt(f),
        }
    }
}

impl From<proxmox_client::Error> for LockedSdnClientError {
    fn from(value: proxmox_client::Error) -> Self {
        Self::Client(value)
    }
}

impl From<anyhow::Error> for LockedSdnClientError {
    fn from(value: anyhow::Error) -> Self {
        Self::Other(value)
    }
}

impl LockedSdnClient {
    /// Creates a new PveClient for a given [`Remote`] and locks the SDN configuration there.
    ///
    /// # Errors
    ///
    /// This function will return an error if locking the remote fails.
    pub async fn new(
        remote: &Remote,
        allow_pending: impl Into<Option<bool>>,
    ) -> Result<Self, LockedSdnClientError> {
        let client = connect(remote)?;

        let params = CreateSdnLock {
            allow_pending: allow_pending.into(),
        };

        client
            .acquire_sdn_lock(params)
            .await
            .map(|lock_token| Self { lock_token, client })
            .map_err(LockedSdnClientError::from)
    }

    /// proxies [`PveClient::create_vnet`] and adds lock_token to the passed parameters before
    /// making the call.
    pub async fn create_vnet(&self, mut params: CreateVnet) -> Result<(), proxmox_client::Error> {
        params.lock_token = Some(self.lock_token.clone());

        self.client.create_vnet(params).await
    }

    /// proxies [`PveClient::create_zone`] and adds lock_token to the passed parameters before
    /// making the call.
    pub async fn create_zone(&self, mut params: CreateZone) -> Result<(), proxmox_client::Error> {
        params.lock_token = Some(self.lock_token.clone());

        self.client.create_zone(params).await
    }

    /// applies the changes made while the client was locked and returns the UPID of the reload
    /// task, keeping the lock.
    ///
    /// Without a lock, PVE accepts any token, so a rollback after a failed request that was
    /// applied nevertheless could discard pending changes made by others in the meantime. Release
    /// the lock with [`Self::release`] once applying succeeded.
    pub async fn apply(&self) -> Result<PveUpid, proxmox_client::Error> {
        let params = ReloadSdn {
            lock_token: Some(self.lock_token.clone()),
            release_lock: Some(false),
        };

        self.client.sdn_apply(params).await
    }

    /// releases the lock on the [`PveClient`] without applying pending changes.
    pub async fn release(
        self,
        force: impl Into<Option<bool>>,
    ) -> Result<Arc<dyn PveClient + Send + Sync>, proxmox_client::Error> {
        let params = ReleaseSdnLock {
            force: force.into(),
            lock_token: Some(self.lock_token),
        };

        self.client.release_sdn_lock(params).await?;
        Ok(self.client)
    }

    /// rolls back all pending changes and then releases the lock
    pub async fn rollback_and_release(
        self,
    ) -> Result<Arc<dyn PveClient + Send + Sync>, proxmox_client::Error> {
        let params = RollbackSdn {
            lock_token: Some(self.lock_token),
            release_lock: Some(true),
        };

        self.client.rollback_sdn_changes(params).await?;
        Ok(self.client)
    }
}

/// Context for [`LockedSdnClient`] stored in [`LockedSdnClients`].
pub struct LockedSdnClientContext<C> {
    remote_id: String,
    data: C,
}

impl<C> LockedSdnClientContext<C> {
    fn new(remote_id: String, data: C) -> Self {
        Self { remote_id, data }
    }

    pub fn remote_id(&self) -> &str {
        &self.remote_id
    }

    pub fn data(&self) -> &C {
        &self.data
    }
}

/// A collection abstracting [`LockedSdnClient`] for multiple locked remotes.
///
/// It can be used for running the same command across multiple remotes, while automatically
/// handling rollback and releasing locks in case of failures across all remotes. If an API call
/// made to one of the remotes fails, then this client will automatically take care of rolling back
/// all changes made during the transaction and then releasing the locks.
pub struct LockedSdnClients<C> {
    clients: Vec<(LockedSdnClient, LockedSdnClientContext<C>)>,
}

impl<C> LockedSdnClients<C> {
    /// A convenience function for creating locked clients for multiple remotes.
    ///
    /// For each remote a Context can be specified, which will be supplied to all callbacks that
    /// are using this [`LockedSdnClients`] to make calls across all remotes.
    ///
    /// # Errors
    ///
    /// This function will return an error if:
    /// * the remote configuration cannot be read
    /// * any of the supplied remotes is not contained in the configuration
    /// * locking the configuration on any remote fails
    ///
    /// If necessary, the configuration of all remotes will be unlocked, if possible.
    pub async fn from_remote_names<I: IntoIterator<Item = (String, C)>>(
        remote_names: I,
        allow_pending: bool,
    ) -> Result<Self, anyhow::Error> {
        let (remote_config, _) = pdm_config::remotes::config()?;

        // Validate first so an unknown remote cannot leak an earlier lock, and lock in remote-ID
        // order so only one concurrent request fails when locking the same remotes.
        let mut resolved = Vec::new();
        for (remote_name, context) in remote_names {
            let remote = get_remote(&remote_config, &remote_name)?;
            resolved.push((remote, remote_name, context));
        }
        resolved.sort_by(|(a, _, _), (b, _, _)| a.id.cmp(&b.id));
        if let Some(dup) = resolved.windows(2).find(|w| w[0].0.id == w[1].0.id) {
            bail!("duplicate remote '{}' in sdn lock request", dup[0].0.id);
        }

        let mut clients = Vec::with_capacity(resolved.len());

        for (remote, remote_name, context) in resolved {
            proxmox_log::info!("acquiring lock for remote {}", remote.id);

            match LockedSdnClient::new(remote, allow_pending).await {
                Ok(client) => {
                    let context = LockedSdnClientContext::new(remote_name, context);
                    clients.push((client, context));
                }
                Err(error) => {
                    proxmox_log::info!(
                        "encountered an error when locking a remote, releasing all locks"
                    );

                    for (client, ctx) in clients {
                        proxmox_log::info!("releasing lock for remote {}", ctx.remote_id);

                        if let Err(error) = client.release(false).await {
                            proxmox_log::error!(
                                "could not release lock for remote {}: {}",
                                ctx.remote_id,
                                crate::remote_error::describe(&error)
                            )
                        }
                    }

                    let reason = match &error {
                        LockedSdnClientError::Client(proxmox_client::Error::Api(status, _msg))
                            if *status == 501 =>
                        {
                            bail!(
                                "remote {} does not support the sdn locking api, please upgrade to PVE 9 or newer!",
                                remote.id
                            )
                        }
                        LockedSdnClientError::Client(error) => crate::remote_error::describe(error),
                        LockedSdnClientError::Other(error) => {
                            crate::remote_error::describe_error(error)
                        }
                    };
                    bail!(
                        "could not lock sdn configuration for remote {}: {reason}",
                        remote.id
                    );
                }
            };
        }

        Ok(Self { clients })
    }

    /// Executes the given callback for each [`LockedSdnClient`] in this collection.
    ///
    /// On error, it tries to rollback the configuration of *all* locked clients, releases the lock
    /// and returns the error. If rollbacking fails, an error will be logged and no further action
    /// is taken.
    pub async fn for_each<F>(self, callback: F) -> Result<Self, anyhow::Error>
    where
        F: AsyncFn(
            &LockedSdnClient,
            &LockedSdnClientContext<C>,
        ) -> Result<(), proxmox_client::Error>,
    {
        let futures = self.clients.iter().map(|(client, context)| {
            callback(client, context)
                .map_ok(|_| context.remote_id())
                .map_err(|err| (err, context.remote_id()))
        });

        let mut errors = false;

        for result in join_all(futures).await {
            match result {
                Ok(remote_id) => {
                    proxmox_log::info!("successfully executed transaction on remote {remote_id}");
                }
                Err((error, remote_id)) => {
                    proxmox_log::error!(
                        "failed to execute transaction on remote {remote_id}: {}",
                        crate::remote_error::describe(&error)
                    );
                    errors = true;
                }
            }
        }

        if errors {
            Self::rollback_and_release(self.clients).await;

            bail!("running the transaction failed on at least one remote!");
        }

        Ok(self)
    }

    /// Rolls back the pending changes of the given clients and releases their locks.
    ///
    /// Failures are logged, as there is nothing left to do for the caller.
    async fn rollback_and_release(clients: Vec<(LockedSdnClient, LockedSdnClientContext<C>)>) {
        let mut rollback_futures = FuturesUnordered::new();

        for (client, ctx) in clients {
            let ctx = Arc::new(ctx);
            let err_ctx = ctx.clone();

            rollback_futures.push(
                client
                    .rollback_and_release()
                    .map_ok(|_| ctx)
                    .map_err(|err| (err, err_ctx)),
            );
        }

        while let Some(result) = rollback_futures.next().await {
            match result {
                // older versions of PVE 9 potentially return 1 instead of an empty body, which
                // can trigger an BadApi Error in the client. Ignore the error here to work around
                // this issue.
                Ok(ctx) | Err((proxmox_client::Error::BadApi(_, _), ctx)) => {
                    proxmox_log::info!(
                        "rolled back pending sdn changes and released the lock on remote {}",
                        ctx.remote_id()
                    )
                }
                Err((error, ctx)) => {
                    proxmox_log::error!(
                        "could not roll back and unlock the sdn configuration of remote {}: {} - if it is still locked, check its pending changes and unlock it via 'pvesh delete /cluster/sdn/lock --force 1'",
                        ctx.remote_id(),
                        crate::remote_error::describe(&error)
                    )
                }
            }
        }
    }

    // pve-http-server TCP connection timeout is 5 seconds, use a lower amount with some margin for
    // latency in order to avoid re-opening TCP connections for every polling request.
    const POLLING_INTERVAL: Duration = Duration::from_secs(3);

    /// Convenience function for polling a running task on a PVE remote.
    ///
    /// It polls a given task on a given node, waiting for the task to finish successfully.
    ///
    /// # Errors
    ///
    /// This function will return an error if:
    /// * There was a problem querying the task status (this does not necessarily mean the task failed).
    /// * The task finished unsuccessfully.
    async fn poll_task(
        node: String,
        upid: RemoteUpid,
        client: Arc<dyn PveClient + Send + Sync>,
    ) -> Result<RemoteUpid, anyhow::Error> {
        loop {
            tokio::time::sleep(Self::POLLING_INTERVAL).await;

            let status = client.get_task_status(&node, upid.upid()).await?;

            if !status.is_running() {
                if status.finished_successfully() == Some(true) {
                    return Ok(upid);
                } else {
                    bail!(
                        "task did not finish successfully on remote {}",
                        upid.remote()
                    );
                }
            }
        }
    }

    /// Applies and Reloads the SDN configuration for all locked clients.
    ///
    /// This function tries to apply the SDN configuration for all supplied locked clients and, if
    /// it was successful, to reload the SDN configuration of the remote. It logs success and error
    /// messages via proxmox_log. Remotes where applying failed are rolled back and unlocked, but
    /// remotes where it succeeded cannot be rolled back anymore, so this function then returns an
    /// error if applying or reloading the configuration was unsuccessful on at least one remote.
    /// The lock of a remote is only released after applying succeeded, see
    /// [`LockedSdnClient::apply`].
    ///
    /// # Errors This function returns an error if applying or reloading the configuration on one
    /// of the remotes failed. It will always wait for all futures to finish and only return an
    /// error afterwards.
    pub async fn apply_and_release(self) -> Result<(), anyhow::Error> {
        let apply_futures = self.clients.into_iter().map(|(client, ctx)| async move {
            let upid = match client.apply().await {
                Ok(upid) => upid,
                Err(error) => {
                    proxmox_log::error!(
                        "failed to apply sdn configuration on remote {}: {}, not reloading",
                        ctx.remote_id(),
                        crate::remote_error::describe(&error)
                    );
                    return Err((client, ctx));
                }
            };

            proxmox_log::info!(
                "successfully applied sdn config on remote {}",
                ctx.remote_id()
            );

            let pve_client = Arc::clone(&client.client);
            let release_failed = match client.release(false).await {
                // Older PVE 9 versions may answer with an unexpected body, like for the rollback.
                Ok(_) | Err(proxmox_client::Error::BadApi(_, _)) => false,
                Err(error) => {
                    proxmox_log::error!(
                        "could not release the sdn lock on remote {}: {} - if it is still locked, unlock it via 'pvesh delete /cluster/sdn/lock --force 1'",
                        ctx.remote_id(),
                        crate::remote_error::describe(&error)
                    );
                    true
                }
            };
            Ok((ctx, upid, pve_client, release_failed))
        });

        let mut reload_futures = FuturesUnordered::new();
        let mut failed_clients = Vec::new();
        let mut errors = false;

        // Each apply future also releases its lock, so neither a slow apply nor a slow unlock
        // can delay another remote's unlock.
        for result in join_all(apply_futures).await {
            let (ctx, upid, pve_client, release_failed) = match result {
                Ok(applied) => applied,
                Err(failed) => {
                    failed_clients.push(failed);
                    continue;
                }
            };
            errors |= release_failed;

            let Ok(remote_upid) =
                RemoteUpid::try_from((ctx.remote_id(), upid.to_string().as_str()))
            else {
                proxmox_log::error!("invalid UPID received from PVE: {upid}");
                errors = true;
                continue;
            };

            reload_futures.push(
                Self::poll_task(upid.node.clone(), remote_upid, pve_client)
                    .map_err(move |err| (err, ctx)),
            );
        }

        if !failed_clients.is_empty() {
            errors = true;
            Self::rollback_and_release(failed_clients).await;
        }

        proxmox_log::info!(
            "Waiting for reload tasks to finish on all remotes, this can take awhile"
        );

        while let Some(result) = reload_futures.next().await {
            match result {
                Ok(upid) => {
                    proxmox_log::info!(
                        "successfully reloaded configuration on remote {}",
                        upid.remote()
                    );
                }
                Err((error, ctx)) => {
                    proxmox_log::error!(
                        "could not reload configuration on remote {}: {}",
                        ctx.remote_id(),
                        crate::remote_error::describe_error(&error)
                    );

                    errors = true;
                }
            }
        }

        if errors {
            bail!("failed to apply configuration on at least one remote");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use http::StatusCode;
    use serde_json::json;

    use pve_api_types::client::PveClient;
    use pve_api_types::{PveUpid, ReleaseSdnLock, ReloadSdn, RollbackSdn, TaskStatus};

    use super::{LockedSdnClient, LockedSdnClientContext, LockedSdnClients};

    const UPID: &str = "UPID:node:0000C530:001C9BEC:6900A000:reloadnetworkall::root@pam:";

    type Requests = Arc<Mutex<Vec<&'static str>>>;

    #[derive(Clone, Copy, PartialEq)]
    enum Apply {
        Succeeds,
        Slow,
        Fails,
        /// The configuration is applied, but the response gets lost.
        Unanswered,
    }

    /// Records the SDN requests made to one remote and tracks its lock like PVE does.
    struct SdnClient {
        apply: Apply,
        locked: Mutex<bool>,
        requests: Requests,
    }

    #[async_trait::async_trait]
    impl PveClient for SdnClient {
        async fn sdn_apply(&self, params: ReloadSdn) -> Result<PveUpid, proxmox_client::Error> {
            self.requests.lock().unwrap().push("apply");
            if self.apply == Apply::Slow {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            if self.apply == Apply::Fails {
                return Err(proxmox_client::Error::Api(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not commit SDN config".to_string(),
                ));
            }
            if params.release_lock != Some(false) {
                *self.locked.lock().unwrap() = false;
            }
            match self.apply {
                Apply::Unanswered => Err(proxmox_client::Error::Client("connection reset".into())),
                _ => Ok(UPID.parse().unwrap()),
            }
        }

        async fn release_sdn_lock(
            &self,
            _params: ReleaseSdnLock,
        ) -> Result<(), proxmox_client::Error> {
            self.requests.lock().unwrap().push("release");
            *self.locked.lock().unwrap() = false;
            Ok(())
        }

        async fn rollback_sdn_changes(
            &self,
            _params: RollbackSdn,
        ) -> Result<(), proxmox_client::Error> {
            // Without a lock, PVE accepts the token and discards pending changes of anybody.
            let was_locked = std::mem::replace(&mut *self.locked.lock().unwrap(), false);
            self.requests.lock().unwrap().push(if was_locked {
                "rollback"
            } else {
                "rollback without lock"
            });
            Ok(())
        }

        async fn get_task_status(
            &self,
            _node: &str,
            _upid: &str,
        ) -> Result<TaskStatus, proxmox_client::Error> {
            self.requests.lock().unwrap().push("status");
            Ok(serde_json::from_value(json!({
                "exitstatus": "OK",
                "id": "",
                "node": "node",
                "pid": 50480,
                "pstart": 1875948,
                "starttime": 0x6900A000,
                "status": "stopped",
                "type": "reloadnetworkall",
                "upid": UPID,
                "user": "root@pam",
            }))
            .unwrap())
        }
    }

    fn locked_client(
        remote: &str,
        apply: Apply,
        requests: &Requests,
    ) -> (LockedSdnClient, LockedSdnClientContext<()>) {
        let client = LockedSdnClient {
            lock_token: "lock-token".to_string(),
            client: Arc::new(SdnClient {
                apply,
                locked: Mutex::new(true),
                requests: Arc::clone(requests),
            }),
        };
        (client, LockedSdnClientContext::new(remote.to_string(), ()))
    }

    #[tokio::test(start_paused = true)]
    async fn successful_apply_unlocks_before_other_applies_finish() {
        let fast_requests = Requests::default();
        let slow_requests = Requests::default();
        let clients = LockedSdnClients {
            clients: vec![
                locked_client("remote-a", Apply::Slow, &slow_requests),
                locked_client("remote-b", Apply::Succeeds, &fast_requests),
            ],
        };

        let mut apply = std::pin::pin!(clients.apply_and_release());
        assert!(futures::poll!(&mut apply).is_pending());
        assert_eq!(*slow_requests.lock().unwrap(), ["apply"]);
        assert_eq!(*fast_requests.lock().unwrap(), ["apply", "release"]);
        apply.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn failed_apply_rolls_back_only_while_locked() {
        let applied_requests = Requests::default();
        let failed_requests = Requests::default();
        let unanswered_requests = Requests::default();

        let clients = LockedSdnClients {
            clients: vec![
                locked_client("remote-a", Apply::Succeeds, &applied_requests),
                locked_client("remote-b", Apply::Fails, &failed_requests),
                locked_client("remote-c", Apply::Unanswered, &unanswered_requests),
            ],
        };
        clients
            .apply_and_release()
            .await
            .expect_err("a failed apply was reported as success");

        assert_eq!(
            *applied_requests.lock().unwrap(),
            ["apply", "release", "status"]
        );
        assert_eq!(*failed_requests.lock().unwrap(), ["apply", "rollback"]);
        assert_eq!(*unanswered_requests.lock().unwrap(), ["apply", "rollback"]);
    }
}
