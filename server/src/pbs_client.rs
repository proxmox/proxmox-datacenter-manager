//! Manage PBS instances.
//!
//! Within PDM we do not need the code for creating and streaming backups and just want some basic
//! API calls. This is a more organized client than what we get via the `pdm-client` crate within
//! the PBS repo, which is huge and messy...

use anyhow::bail; // don't import Error as default error in here
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};

use proxmox_client::{ApiPathBuilder, ApiResponseData, Error, HttpApiClient};
use proxmox_router::stream::JsonRecords;
use proxmox_schema::api;
use proxmox_section_config::typed::SectionConfigData;

use pbs_api_types::{Authid, BasicRealmInfo, Tokenname, TokennameRef, Userid};

use pdm_api_types::remotes::{Remote, RemoteType};

pub fn get_remote<'a>(
    config: &'a SectionConfigData<Remote>,
    id: &str,
) -> Result<&'a Remote, anyhow::Error> {
    let remote = crate::api::remotes::get_remote(config, id)?;
    if remote.ty != RemoteType::Pbs {
        bail!("remote {id:?} is not a pbs remote");
    }
    Ok(remote)
}

pub async fn connect_or_login(
    remote: &Remote,
) -> Result<Box<PbsClient<proxmox_client::Client>>, anyhow::Error> {
    crate::connection::make_pbs_client_and_login(remote).await
}

pub fn connect(remote: &Remote) -> Result<Box<PbsClient>, anyhow::Error> {
    crate::connection::make_pbs_client(remote)
}

pub fn connect_to_remote(
    config: &SectionConfigData<Remote>,
    id: &str,
) -> Result<Box<PbsClient>, anyhow::Error> {
    connect(get_remote(config, id)?)
}

/// Load remote config, look up a PBS remote by id and connect.
pub fn connect_to_remote_by_id(id: &str) -> Result<Box<PbsClient>, anyhow::Error> {
    let (remotes, _) = pdm_config::remotes::config()?;
    connect_to_remote(&remotes, id)
}

/// A PBS API client.
///
/// Defaults to wrapping a `MultiClient` so it shares the same per-request timeout, node failover
/// and reachability tracking as the PVE client; the login path (`make_pbs_client_and_login`) wraps
/// a raw `proxmox_client::Client` instead.
pub struct PbsClient<C: HttpApiClient = crate::connection::MultiClient>(pub C);

#[api]
/// Create token response.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct CreateTokenResponse {
    /// The token id.
    pub tokenid: String,

    /// API token value used for authentication.
    pub value: String,
}

#[api]
/// Create token parameters.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct CreateToken {
    /// The comment
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// Enable the token
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable: Option<bool>,
    /// Set a token expiration
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expire: Option<i64>,
}

#[api]
/// Update ACL parameters.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct UpdateAcl {
    /// The ACL path.
    pub path: String,
    /// The Authid (user or token)
    pub auth_id: Authid,
    /// The permission role.
    pub role: pbs_api_types::Role,
    /// If the ACL should also propagate to all elements below the path.
    pub propagate: bool,
}

#[api]
/// List datastore namespace parameters.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct DatstoreListNamespaces {
    // FIXME: this is "store" in PBS, but the PDM router path variable uses "datastore"
    /// The datastore ID.
    pub datastore: String,
    /// The parent namespace from which the (child) namespaces should be listed.
    pub parent: Option<pbs_api_types::BackupNamespace>,
    /// The maximum depth that namespaces should be (recursively) listed.
    pub max_depth: Option<usize>,
}

#[api]
/// Parameters for updating the APT database
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct AptUpdateParams {
    /// Send notification in case of new updates.
    pub notify: Option<bool>,
    /// Don't show progress information in the output.
    pub quiet: Option<bool>,
}

// TODO: This is incomplete, it only contains the parameters needed for remote task fetching.
// Ideally, the task list API in PBS would use a parameter struct defined in pbs-api-types, which
// is then also used here.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct ListTasks {
    /// Only list this number of tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,

    /// Only list tasks since this UNIX epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
}

#[api]
// TODO: The task-status APIs in PBS as well as PDM don't have a
// proper type defined anywhere. This should be moved to a shared crate
// and then the API handlers adapted.
/// One line in the task log.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct TaskLogLine {
    /// Line number
    pub n: i64,

    /// Line text
    pub t: String,
}

impl<C: HttpApiClient<Body = proxmox_http::Body>> PbsClient<C> {
    /// API version details, including some parts of the global datacenter config.
    pub async fn version(&self) -> Result<pve_api_types::VersionResponse, Error> {
        Ok(self.0.get("/api2/extjs/version").await?.expect_json()?.data)
    }

    /// List available authentication realms (domains).
    pub async fn list_domains(&self) -> Result<Vec<BasicRealmInfo>, Error> {
        let url = "/api2/extjs/access/domains";
        Ok(self.0.get(url).await?.expect_json()?.data)
    }

    /// List the datastores.
    pub async fn list_datastores(&self) -> Result<Vec<pbs_api_types::DataStoreConfig>, Error> {
        let path = "/api2/extjs/config/datastore";
        Ok(self.0.get(path).await?.expect_json()?.data)
    }

    /// List the namespaces of a datastores.
    pub async fn list_datastore_namespaces(
        &self,
        param: DatstoreListNamespaces,
    ) -> Result<Vec<pbs_api_types::NamespaceListItem>, Error> {
        let datastore = param.datastore;
        let path =
            ApiPathBuilder::new(format!("/api2/extjs/admin/datastore/{datastore}/namespace"))
                .maybe_arg("parent", &param.parent)
                .maybe_arg("max-depth", &param.max_depth)
                .build();
        Ok(self.0.get(&path).await?.expect_json()?.data)
    }

    /// List a datastore's snapshots.
    pub async fn list_snapshots(
        &self,
        datastore: &str,
        namespace: Option<&str>,
    ) -> Result<JsonRecords<pbs_api_types::SnapshotListItem>, anyhow::Error> {
        let path = ApiPathBuilder::new(format!("/api2/json/admin/datastore/{datastore}/snapshots"))
            .maybe_arg("ns", &namespace)
            .build();
        let response = self
            .0
            .streaming_request(http::Method::GET, &path, None::<()>)
            .await?;

        let body = response
            .body
            .ok_or_else(|| Error::Other("missing response body"))?;

        if response.status == 200 {
            if response
                .content_type
                .is_some_and(|c| c.starts_with("application/json-seq"))
            {
                Ok(JsonRecords::from_body(body))
            } else {
                let response: JsonData<_> = serde_json::from_slice(
                    &body
                        .collect()
                        .await
                        .map_err(|err| {
                            Error::Anyhow(Box::new(err).context("failed to retrieve response body"))
                        })?
                        .to_bytes(),
                )?;
                Ok(JsonRecords::from_vec(response.data))
            }
        } else {
            let data = body
                .collect()
                .await
                .map_err(|err| {
                    Error::Anyhow(Box::new(err).context("failed to retrieve response body"))
                })?
                .to_bytes();
            let error = String::from_utf8_lossy(&data).into_owned();
            Err(anyhow::Error::msg(error))
        }
    }

    /// Create an API token on the PBS remote and give it the Admin ACL on everything.
    ///
    /// A token whose ACL could not be assigned is deleted again, so a failure does not leave a
    /// privilege-less token behind that a retry with the same name would then trip over.
    pub async fn create_admin_token(
        &self,
        userid: Userid,
        tokenid: Tokenname,
        params: CreateToken,
    ) -> Result<CreateTokenResponse, Error> {
        let path = format!(
            "/api2/extjs/access/users/{userid}/token/{}",
            tokenid.as_str()
        );
        let token = self.0.post(&path, &params).await?.expect_json()?.data;

        // NOTE: While PVE has configurable privilege separation between user and tokens, PBS
        // avoided that to make tokens safer by default, so we need to give out an ACL explicitly.
        //
        // for now always make the resulting token a full admin one, but we probably want to allow
        // having some very coarse roles here, like admin and audit for when PDM is used mostly for
        // monitoring.
        let acl = UpdateAcl {
            auth_id: (userid.clone(), Some(tokenid.clone())).into(),
            path: "/".to_string(),
            role: pbs_api_types::Role::Admin,
            propagate: true,
        };

        // The ExtJS formatter reports API errors inside a successful HTTP response, so the body
        // must be checked to notice a rejected ACL update at all.
        let acl_result = match self.0.put("/api2/extjs/access/acl", &acl).await {
            Ok(response) => response.nodata(),
            Err(err) => Err(err),
        };
        if let Err(err) = acl_result {
            return Err(match self.delete_token(&userid, &tokenid).await {
                Ok(()) => err,
                // Report the failed cleanup, as the caller cannot tell a deleted token from a
                // remaining one otherwise. Either request may have succeeded with only its answer
                // lost, so the message claims nothing certain.
                Err(cleanup_err) => Error::Anyhow(anyhow::format_err!(
                    "setting the ACL for the new token '{userid}!{}' failed ({}), and deleting \
                     the token could not be confirmed ({})",
                    tokenid.as_str(),
                    crate::remote_error::describe(&err),
                    crate::remote_error::describe(&cleanup_err),
                )),
            });
        }

        Ok(token)
    }

    /// Delete API token from the PBS remote.
    pub async fn delete_token(&self, userid: &Userid, tokenid: &TokennameRef) -> Result<(), Error> {
        let path = format!(
            "/api2/extjs/access/users/{}/token/{}",
            percent_encoding::percent_encode(
                userid.as_str().as_bytes(),
                percent_encoding::NON_ALPHANUMERIC
            ),
            tokenid.as_str()
        );
        self.0.delete(&path).await?.nodata()?;
        Ok(())
    }

    /// Return the status the Proxmox Backup Server instance
    pub async fn node_status(&self) -> Result<pbs_api_types::NodeStatus, Error> {
        let path = "/api2/extjs/nodes/localhost/status";
        Ok(self.0.get(path).await?.expect_json()?.data)
    }

    /// Reboot or shut down the Proxmox Backup Server.
    pub async fn node_power_command(
        &self,
        command: pdm_api_types::NodePowerCommand,
    ) -> Result<(), Error> {
        let path = "/api2/extjs/nodes/localhost/status";
        self.0
            .post(path, &serde_json::json!({ "command": command }))
            .await?
            .nodata()
    }

    /// Return a term ticket for calling the vncwebsocket endpoint
    pub async fn node_shell_termproxy(&self) -> Result<pbs_api_types::NodeShellTicket, Error> {
        let path = "/api2/extjs/nodes/localhost/termproxy";
        Ok(self.0.post_without_body(path).await?.expect_json()?.data)
    }

    /// Return the node config of the Proxmox Backup Server instance
    pub async fn node_config(&self) -> Result<pbs_api_types::NodeConfig, Error> {
        let path = "/api2/extjs/nodes/localhost/config";
        Ok(self.0.get(path).await?.expect_json()?.data)
    }

    /// Return the datastore status
    pub async fn datastore_status(
        &self,
        datastore: &str,
    ) -> Result<pbs_api_types::DataStoreStatus, Error> {
        let path = format!("/api2/extjs/admin/datastore/{datastore}/status");
        Ok(self.0.get(&path).await?.expect_json()?.data)
    }

    /// Return datastore usages and estimates
    pub async fn datastore_usage(
        &self,
    ) -> Result<Vec<pbs_api_types::DataStoreStatusListItem>, Error> {
        let path = "/api2/extjs/status/datastore-usage";
        Ok(self.0.get(path).await?.expect_json()?.data)
    }

    /// Return backup server metrics.
    pub async fn metrics(
        &self,
        history: Option<bool>,
        start_time: Option<i64>,
    ) -> Result<pbs_api_types::Metrics, Error> {
        let path = ApiPathBuilder::new("/api2/extjs/status/metrics")
            .maybe_arg("history", &history)
            .maybe_arg("start-time", &start_time)
            .build();

        Ok(self.0.get(&path).await?.expect_json()?.data)
    }

    /// Return PBS subscription info.
    pub async fn get_subscription(&self) -> Result<proxmox_subscription::SubscriptionInfo, Error> {
        Ok(self
            .0
            .get("/api2/extjs/nodes/localhost/subscription")
            .await?
            .expect_json()?
            .data)
    }

    /// Write a new subscription key on the PBS node and trigger a fresh shop-side check.
    pub async fn set_subscription(
        &self,
        params: proxmox_subscription::SetSubscription,
    ) -> Result<(), Error> {
        self.0
            .put("/api2/extjs/nodes/localhost/subscription", &params)
            .await?
            .nodata()
    }

    /// Tear down the subscription on the PBS node.
    pub async fn delete_subscription(&self) -> Result<(), Error> {
        self.0
            .delete("/api2/extjs/nodes/localhost/subscription")
            .await?
            .nodata()
    }

    /// Trigger a fresh shop-side check of the stored subscription on the PBS node. With
    /// `force=true` the request bypasses PBS's on-disk cache and always hits the shop.
    pub async fn check_subscription(
        &self,
        params: proxmox_subscription::UpdateSubscription,
    ) -> Result<(), Error> {
        self.0
            .post("/api2/extjs/nodes/localhost/subscription", &params)
            .await?
            .nodata()
    }

    /// Return a list of available system updates.
    pub async fn list_available_updates(&self) -> Result<Vec<pbs_api_types::APTUpdateInfo>, Error> {
        Ok(self
            .0
            .get("/api2/extjs/nodes/localhost/apt/update")
            .await?
            .expect_json()?
            .data)
    }

    /// Update the APT database.
    pub async fn update_apt_database(
        &self,
        params: AptUpdateParams,
    ) -> Result<pbs_api_types::UPID, Error> {
        Ok(self
            .0
            .post("/api2/extjs/nodes/localhost/apt/update", &params)
            .await?
            .expect_json()?
            .data)
    }

    /// Get changelog for a single package.
    ///
    /// `package`: Package name to get the changelog of.
    /// `version`: Package version to get changelog of. Omit to use candidate version.
    pub async fn get_package_changelog(
        &self,
        package: String,
        version: Option<String>,
    ) -> Result<String, Error> {
        let path = ApiPathBuilder::new("/api2/extjs/nodes/localhost/apt/changelog")
            .arg("name", &package)
            .maybe_arg("version", &version)
            .build();

        Ok(self.0.get(&path).await?.expect_json()?.data)
    }

    /// Get the changelog entries for pending updates, grouped by source package.
    pub async fn get_update_changelogs(
        &self,
    ) -> Result<Vec<proxmox_apt_history::TransactionChangelog>, Error> {
        let url = "/api2/extjs/nodes/localhost/apt/update-changelogs";
        Ok(self.0.get(url).await?.expect_json()?.data)
    }

    /// List the APT transactions, newest first.
    pub async fn list_apt_history(
        &self,
        options: &proxmox_apt_history::HistoryListOptions,
    ) -> Result<Vec<proxmox_apt_history::HistoryEntry>, Error> {
        let path = ApiPathBuilder::new("/api2/extjs/nodes/localhost/apt/history")
            .maybe_arg("since", &options.since)
            .maybe_arg("until", &options.until)
            .maybe_arg("package", &options.package)
            .maybe_arg("limit", &options.limit)
            .build();
        Ok(self.0.get(&path).await?.expect_json()?.data)
    }

    /// Get the terminal output of an APT transaction, `format` is "plain" or "styled".
    pub async fn get_apt_term_log(
        &self,
        start_time: i64,
        start_index: Option<u32>,
        format: Option<&str>,
    ) -> Result<String, Error> {
        let path = ApiPathBuilder::new("/api2/extjs/nodes/localhost/apt/termlog")
            .arg("start-time", start_time)
            .maybe_arg("start-index", &start_index)
            .maybe_arg("format", &format)
            .build();
        Ok(self.0.get(&path).await?.expect_json()?.data)
    }

    /// Get the changelog entries for the package changes of an APT transaction.
    pub async fn get_transaction_changelogs(
        &self,
        start_time: i64,
        start_index: Option<u32>,
    ) -> Result<Vec<proxmox_apt_history::TransactionChangelog>, Error> {
        let path = ApiPathBuilder::new("/api2/extjs/nodes/localhost/apt/transaction-changelogs")
            .arg("start-time", start_time)
            .maybe_arg("start-index", &start_index)
            .build();
        Ok(self.0.get(&path).await?.expect_json()?.data)
    }

    /// Get the changelog of an installed package, optionally limited to a version range.
    pub async fn get_installed_changelog(
        &self,
        name: &str,
        since_version: Option<&str>,
        to_version: Option<&str>,
    ) -> Result<Vec<proxmox_deb_changelog::ChangelogEntry>, Error> {
        let path = ApiPathBuilder::new("/api2/extjs/nodes/localhost/apt/installed-changelog")
            .arg("name", name)
            .maybe_arg("since-version", &since_version)
            .maybe_arg("to-version", &to_version)
            .build();
        Ok(self.0.get(&path).await?.expect_json()?.data)
    }

    /// Return a list of the most important package versions.
    pub async fn get_package_versions(&self) -> Result<Vec<pbs_api_types::APTUpdateInfo>, Error> {
        Ok(self
            .0
            .get("/api2/extjs/nodes/localhost/apt/versions")
            .await?
            .expect_json()?
            .data)
    }

    /// Get APT repository information.
    pub async fn get_apt_repositories(
        &self,
    ) -> Result<pbs_api_types::APTRepositoriesResult, Error> {
        let url = "/api2/extjs/nodes/localhost/apt/repositories";
        Ok(self.0.get(url).await?.expect_json()?.data)
    }

    /// Get list of tasks.
    ///
    /// `params`: Filters specifying which tasks to get.
    pub async fn get_task_list(
        &self,
        params: ListTasks,
    ) -> Result<Vec<pbs_api_types::TaskListItem>, Error> {
        let ListTasks { limit, since } = params;

        let url = ApiPathBuilder::new("/api2/extjs/nodes/localhost/tasks".to_string())
            .maybe_arg("limit", &limit)
            .maybe_arg("since", &since)
            .build();

        Ok(self.0.get(&url).await?.expect_json()?.data)
    }

    /// Read task log.
    pub async fn get_task_log(
        &self,
        upid: &str,
        download: Option<bool>,
        limit: Option<u64>,
        start: Option<u64>,
    ) -> Result<ApiResponseData<Vec<TaskLogLine>>, Error> {
        let url = ApiPathBuilder::new(format!("/api2/extjs/nodes/localhost/tasks/{upid}/log"))
            .maybe_bool_arg("download", download)
            .maybe_arg("limit", &limit)
            .maybe_arg("start", &start)
            .build();

        self.0.get(&url).await?.expect_json()
    }

    /// Read task status.
    pub async fn get_task_status(
        &self,
        upid: &str,
    ) -> Result<pdm_api_types::pbs::TaskStatus, Error> {
        let url = format!("/api2/extjs/nodes/localhost/tasks/{upid}/status");
        let response = self.0.get(&url).await?;
        Ok(response.expect_json()?.data)
    }

    /// Stop a task.
    pub async fn stop_task(&self, upid: &str) -> Result<(), Error> {
        let url = format!("/api2/extjs/nodes/localhost/tasks/{upid}");
        self.0.delete(&url).await?.nodata()
    }
}

#[derive(Deserialize)]
struct JsonData<T> {
    data: T,
}
