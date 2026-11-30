//! API for getting a remote update update summary.

use std::future::Future;

use anyhow::{Context, Error};

use pdm_api_types::remotes::RemoteType;
use pdm_api_types::{
    APTRepositoriesResult, NODE_SCHEMA, PRIV_RESOURCE_MODIFY, RemoteUpid, UPID,
    remote_updates::{
        NodePackageVersions, NodeUpdateStatus, RemoteUpdateStatus, RemoteUpdateSummary,
        UpdateSummary,
    },
    remotes::REMOTE_ID_SCHEMA,
};
use pdm_api_types::{PRIV_RESOURCE_AUDIT, VIEW_ID_SCHEMA};
use proxmox_access_control::CachedUserInfo;
use proxmox_apt_api_types::{APTGetChangelogOptions, APTUpdateInfo};
use proxmox_apt_history::{HistoryEntry, HistoryListOptions, TermLogFormat, TransactionChangelog};
use proxmox_deb_changelog::ChangelogEntry;
use proxmox_rest_server::WorkerTask;
use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, list_subdirs_api_method,
};
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;

use crate::views::{self, View};
use crate::{connection, remote_updates};

use super::{get_remote, get_remote_for_node, remotes_to_refresh};

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    ("summary", &Router::new().get(&API_METHOD_UPDATE_SUMMARY)),
    (
        "refresh",
        &Router::new().post(&API_METHOD_REFRESH_REMOTE_UPDATE_SUMMARIES)
    ),
]);

#[api(
    input: {
        properties: {
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
            "include-kernel": {
                description: "Include the cached kernel comparison for nodes with direct remote and node system audit access.",
                type: bool,
                default: false,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Resource.Audit privileges are needed on /resource/{remote}, or on \
            /view/{view} to get the nodes of a view.",
    },
    returns: { type: UpdateSummary }
)]
/// Return available update summary for managed remote nodes.
pub async fn update_summary(
    view: Option<String>,
    include_kernel: bool,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<UpdateSummary, Error> {
    let auth_id = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    if let Some(view) = &view {
        user_info.check_privs(&auth_id, &["view", view], PRIV_RESOURCE_AUDIT, false)?;
    } else if !user_info.any_privs_below(&auth_id, &["resource"], PRIV_RESOURCE_AUDIT)? {
        http_bail!(FORBIDDEN, "user has no access to resources");
    }

    let view = views::get_optional_view(view.as_deref())?;

    let mut update_summary = remote_updates::get_available_updates_summary().await?;

    match view {
        // like for resources, a view grants access to its nodes
        Some(view) => limit_summary_to_view(&mut update_summary, &view),
        None => update_summary.remotes.retain(|remote_name, _| {
            user_info
                .check_privs(
                    &auth_id,
                    &["resource", remote_name],
                    PRIV_RESOURCE_AUDIT,
                    false,
                )
                .is_ok()
        }),
    }

    if include_kernel {
        for (remote, summary) in update_summary.remotes.iter_mut() {
            include_kernels(
                remote,
                summary,
                |path| user_info.lookup_privs(&auth_id, path) & PRIV_RESOURCE_AUDIT != 0,
                remote_updates::get_package_versions_for_remote(remote),
            )
            .await;
        }
    }
    Ok(update_summary)
}

async fn include_kernels(
    remote: &str,
    summary: &mut RemoteUpdateSummary,
    may_audit: impl Fn(&[&str]) -> bool,
    versions: impl Future<Output = Result<Vec<NodePackageVersions>, Error>>,
) {
    if summary.status != RemoteUpdateStatus::Success
        || summary.nodes.is_empty()
        || !may_audit(&["resource", remote])
    {
        return;
    }
    let versions = match versions.await {
        Ok(versions) => versions,
        Err(err) => {
            log::warn!("could not read package versions for remote '{remote}': {err:#}");
            return;
        }
    };
    for versions in versions {
        let Some(node) = summary.nodes.get_mut(&versions.node) else {
            continue;
        };
        // A failed refresh retains the last successful package list. Do not present it as part of
        // a different observation.
        if node.status == NodeUpdateStatus::Success
            && node.last_refresh == versions.last_refresh
            && may_audit(&["resource", remote, "node", &versions.node, "system"])
        {
            node.kernel = versions.kernel_comparison();
        }
    }
}

/// Keep only the nodes of the view in the summary.
///
/// Like for the subscription status, a remote whose update status could not be fetched is kept only
/// if the view includes the remote as a whole.
fn limit_summary_to_view(summary: &mut UpdateSummary, view: &View) {
    summary.remotes.retain(|remote, entry| {
        entry
            .nodes
            .retain(|node, _| view.is_node_included(remote, node));
        if entry.status == RemoteUpdateStatus::Success {
            !entry.nodes.is_empty()
        } else {
            view.is_remote_explicitly_included(remote)
        }
    });
}

#[api(
    access: {
        permission: &Permission::Anybody,
        description: "Resource.Modify privileges are needed on /resource/{remote}",
    },
    returns: { type: UPID }
)]
/// Refresh the update summary of all remotes.
pub fn refresh_remote_update_summaries(rpcenv: &mut dyn RpcEnvironment) -> Result<UPID, Error> {
    let auth_id = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let (config, _) = pdm_config::remotes::config()?;
    let remotes = remotes_to_refresh(config, &user_info, &auth_id)?;

    let upid_str = WorkerTask::spawn(
        "refresh-remote-updates",
        None,
        auth_id.to_string(),
        true,
        |_worker| async {
            // TODO: Add more verbose logging per remote/node, so we can actually see something
            // interesting in the task log.
            remote_updates::refresh_update_summary_cache(remotes).await?;
            Ok(())
        },
    )?;

    upid_str.parse()
}

#[api(
    input: {
        properties: {
            id: {
                schema: REMOTE_ID_SCHEMA,
            },
        },
    },
    returns: {
        description: "The installed package versions of each node of the remote.",
        type: Array,
        items: {
            type: NodePackageVersions,
        },
    },
    access: {
        description: "Only nodes with Resource.Audit on /resource/{id}/node/{node}/system are returned.",
        permission: &Permission::Privilege(&["resource", "{id}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Return the package versions of the nodes of a remote, as of the last update refresh.
pub async fn get_package_versions(
    id: String,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<NodePackageVersions>, Error> {
    let auth_id = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let (config, _digest) = pdm_config::remotes::config()?;
    let remote = get_remote(&config, &id)?;
    crate::connection::ensure_remote_enabled(remote)?;

    let mut versions = remote_updates::get_package_versions_for_remote(&remote.id).await?;
    versions.retain(|entry| {
        user_info
            .check_privs(
                &auth_id,
                &["resource", &remote.id, "node", &entry.node, "system"],
                PRIV_RESOURCE_AUDIT,
                false,
            )
            .is_ok()
    });

    Ok(versions)
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
            },
            node: {
                schema: NODE_SCHEMA,
            },
        },
    },
    returns: {
        description: "A list of packages with available updates.",
        type: Array,
        items: {
            type: APTUpdateInfo
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}", "system"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// List available APT updates for a remote PVE node.
async fn apt_update_available(remote: String, node: String) -> Result<Vec<APTUpdateInfo>, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;
    let remote = get_remote_for_node(&config, &remote, &node)?;

    let updates = remote_updates::list_available_updates(remote.clone(), node).await?;

    Ok(updates)
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
            },
            node: {
                schema: NODE_SCHEMA,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}", "system"], PRIV_RESOURCE_MODIFY, false),
    },
    returns: { type: RemoteUpid }
)]
/// Update the APT database of a remote PVE node.
pub async fn apt_update_database(remote: String, node: String) -> Result<RemoteUpid, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;
    let remote = get_remote_for_node(&config, &remote, &node)?;

    let upid = remote_updates::update_apt_database(remote, &node).await?;

    Ok(upid)
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
            },
            node: {
                schema: NODE_SCHEMA,
            },
            options: {
                type: APTGetChangelogOptions,
                flatten: true,
            },
        },
    },
    returns: {
        description: "The Package changelog.",
        type: String,
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}", "system"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Retrieve the changelog of the specified package for a remote PVE node.
async fn apt_get_changelog(
    remote: String,
    node: String,
    options: APTGetChangelogOptions,
) -> Result<String, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;
    let remote = get_remote_for_node(&config, &remote, &node)?;

    remote_updates::get_changelog(remote, &node, options.name).await
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
            },
            node: {
                schema: NODE_SCHEMA,
            },
        },
    },
    returns: {
        description: "Changelog entries for pending updates, grouped by source package.",
        type: Array,
        items: {
            type: TransactionChangelog,
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}", "system"], PRIV_RESOURCE_MODIFY, false),
    },
)]
/// Get the changelog entries for the pending updates of a remote node.
async fn apt_update_changelogs(
    remote: String,
    node: String,
) -> Result<Vec<TransactionChangelog>, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;
    let remote = get_remote_for_node(&config, &remote, &node)?;

    remote_updates::get_update_changelogs(remote, &node).await
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
            },
            node: {
                schema: NODE_SCHEMA,
            },
        },
    },
    returns: { type: APTRepositoriesResult },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}", "system"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get configured APT repositories.
async fn get_apt_repositories(
    remote: String,
    node: String,
) -> Result<APTRepositoriesResult, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;
    let remote = get_remote_for_node(&config, &remote, &node)?;

    Ok(match remote.ty {
        RemoteType::Pve => {
            let client = connection::make_pve_client(remote)?;
            client.get_apt_repositories(&node).await?
        }
        RemoteType::Pbs => {
            let client = connection::make_pbs_client(remote)?;
            client.get_apt_repositories().await?
        }
    })
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
            },
            node: {
                schema: NODE_SCHEMA,
            },
            options: {
                type: HistoryListOptions,
                flatten: true,
            },
        },
    },
    returns: {
        description: "The APT transactions, newest first.",
        type: Array,
        items: {
            type: HistoryEntry,
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}", "system"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// List the APT transactions of a remote node.
async fn apt_history(
    remote: String,
    node: String,
    options: HistoryListOptions,
) -> Result<Vec<HistoryEntry>, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;
    let remote = get_remote_for_node(&config, &remote, &node)?;

    remote_updates::list_history(remote, &node, options).await
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
            },
            node: {
                schema: NODE_SCHEMA,
            },
            "start-time": {
                description: "Start time of the transaction, as listed in the APT history.",
            },
            "start-index": {
                description: "Start index of the transaction, as listed in the APT history.",
                optional: true,
                default: 0,
            },
            format: {
                type: TermLogFormat,
                optional: true,
            },
        },
    },
    returns: {
        description: "The terminal output.",
        type: String,
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}", "system"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get the terminal output of an APT transaction of a remote node.
async fn apt_term_log(
    remote: String,
    node: String,
    start_time: i64,
    start_index: Option<u32>,
    format: Option<TermLogFormat>,
) -> Result<String, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;
    let remote = get_remote_for_node(&config, &remote, &node)?;

    remote_updates::get_term_log(remote, &node, start_time, start_index, format).await
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
            },
            node: {
                schema: NODE_SCHEMA,
            },
            "start-time": {
                description: "Start time of the transaction, as listed in the APT history.",
            },
            "start-index": {
                description: "Start index of the transaction, as listed in the APT history.",
                optional: true,
                default: 0,
            },
        },
    },
    returns: {
        description: "The changelog entries, grouped by source package.",
        type: Array,
        items: {
            type: TransactionChangelog,
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}", "system"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get the changelog entries for the package changes of an APT transaction of a remote node.
async fn apt_transaction_changelogs(
    remote: String,
    node: String,
    start_time: i64,
    start_index: Option<u32>,
) -> Result<Vec<TransactionChangelog>, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;
    let remote = get_remote_for_node(&config, &remote, &node)?;

    remote_updates::get_transaction_changelogs(remote, &node, start_time, start_index).await
}

#[api(
    input: {
        properties: {
            remote: {
                schema: REMOTE_ID_SCHEMA,
            },
            node: {
                schema: NODE_SCHEMA,
            },
            name: {
                description: "Name of the installed package.",
                type: String,
                max_length: 128,
            },
            "since-version": {
                description: "Only list the entries of versions later than this one.",
                type: String,
                max_length: 128,
                optional: true,
            },
            "to-version": {
                description: "Only list the entries of versions up to including this one.",
                type: String,
                max_length: 128,
                optional: true,
            },
        },
    },
    returns: {
        description: "The changelog entries, usually newest first.",
        type: Array,
        items: {
            type: ChangelogEntry,
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "node", "{node}", "system"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get the Debian changelog of a package installed on a remote node.
async fn apt_installed_changelog(
    remote: String,
    node: String,
    name: String,
    since_version: Option<String>,
    to_version: Option<String>,
) -> Result<Vec<ChangelogEntry>, Error> {
    let (config, _digest) = pdm_config::remotes::config()?;
    let remote = get_remote_for_node(&config, &remote, &node)?;

    remote_updates::get_installed_changelog(remote, &node, name, since_version, to_version).await
}

#[sortable]
const APT_SUBDIRS: SubdirMap = &sorted!([
    (
        "changelog",
        &Router::new().get(&API_METHOD_APT_GET_CHANGELOG),
    ),
    ("history", &Router::new().get(&API_METHOD_APT_HISTORY)),
    (
        "installed-changelog",
        &Router::new().get(&API_METHOD_APT_INSTALLED_CHANGELOG),
    ),
    (
        "repositories",
        &Router::new().get(&API_METHOD_GET_APT_REPOSITORIES),
    ),
    ("termlog", &Router::new().get(&API_METHOD_APT_TERM_LOG)),
    (
        "transaction-changelogs",
        &Router::new().get(&API_METHOD_APT_TRANSACTION_CHANGELOGS),
    ),
    (
        "update",
        &Router::new()
            .get(&API_METHOD_APT_UPDATE_AVAILABLE)
            .post(&API_METHOD_APT_UPDATE_DATABASE),
    ),
    (
        "update-changelogs",
        &Router::new().get(&API_METHOD_APT_UPDATE_CHANGELOGS),
    ),
]);

pub const APT_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(APT_SUBDIRS))
    .subdirs(APT_SUBDIRS);

#[cfg(test)]
mod tests {
    use proxmox_section_config::typed::ApiSectionDataEntry;

    use pdm_api_types::remote_updates::{
        NodeUpdateStatus, NodeUpdateSummary, ProductRepositoryStatus, RemoteUpdateStatus,
        RemoteUpdateSummary, UpdateSummary,
    };
    use pdm_api_types::remotes::RemoteType;
    use pdm_api_types::views::ViewConfigEntry;

    use crate::views::View;

    use super::limit_summary_to_view;

    fn remote_summary(status: RemoteUpdateStatus, nodes: &[&str]) -> RemoteUpdateSummary {
        let mut summary = RemoteUpdateSummary {
            nodes: Default::default(),
            remote_type: RemoteType::Pve,
            status,
            status_message: None,
        };
        for node in nodes {
            summary.nodes.insert(
                node.to_string(),
                NodeUpdateSummary {
                    kernel: None,
                    number_of_updates: 1,
                    last_refresh: 0,
                    versions_last_refresh: None,
                    status: NodeUpdateStatus::Success,
                    status_message: None,
                    versions: Vec::new(),
                    repository_status: ProductRepositoryStatus::Ok,
                },
            );
        }
        summary
    }

    #[tokio::test]
    async fn kernel_comparison_scope() {
        let versions = serde_json::from_value::<super::NodePackageVersions>(serde_json::json!({
            "node": "visible", "last-refresh": 100, "running-kernel": "6.8-1-pve",
            "versions": [{"package": "proxmox-kernel-6.8-1-pve", "version": "6.8-1", "state": "installed"}]
        })).unwrap();
        for (remote_audit, node_audit, last_refresh, expected) in [
            (false, true, 100, false),
            (true, false, 100, false),
            (true, true, 99, false),
            (true, true, 100, true),
        ] {
            let mut summary = remote_summary(RemoteUpdateStatus::Success, &["visible"]);
            summary.nodes.get_mut("visible").unwrap().last_refresh = last_refresh;
            super::include_kernels(
                "r",
                &mut summary,
                |path| match path {
                    ["resource", "r"] => remote_audit,
                    ["resource", "r", "node", "visible", "system"] => node_audit,
                    _ => false,
                },
                async {
                    assert!(remote_audit);
                    Ok(vec![versions.clone()])
                },
            )
            .await;
            assert_eq!(summary.nodes["visible"].kernel.is_some(), expected);
        }
    }

    #[test]
    fn summary_in_view() {
        let config = ViewConfigEntry::parse_section_config(
            "views.cfg",
            "
view: test
    include remote=a
    include remote=failed
    include resource-id=remote/b/node/b1
    exclude resource-id=remote/a/node/a2
    exclude resource-id=remote/failed/node/f2
",
        )
        .unwrap();
        let ViewConfigEntry::View(config) = config.get("test").unwrap();
        let view = View::new(config.clone());

        let mut summary = UpdateSummary::default();
        let remotes = [
            ("a", RemoteUpdateStatus::Success, &["a1", "a2"][..]),
            ("b", RemoteUpdateStatus::Success, &["b1", "b2"]),
            ("c", RemoteUpdateStatus::Success, &["c1"]),
            // a node of a failed remote can still be listed from a refresh of just that node
            ("failed", RemoteUpdateStatus::Error, &["f1", "f2"]),
            ("other-failed", RemoteUpdateStatus::Error, &[]),
            ("unknown", RemoteUpdateStatus::Unknown, &[]),
        ];
        for (name, status, nodes) in remotes {
            summary
                .remotes
                .insert(name.to_string(), remote_summary(status, nodes));
        }

        limit_summary_to_view(&mut summary, &view);

        let mut remaining: Vec<(&str, Vec<&str>)> = summary
            .remotes
            .iter()
            .map(|(remote, entry)| {
                let mut nodes: Vec<&str> = entry.nodes.keys().map(String::as_str).collect();
                nodes.sort();
                (remote.as_str(), nodes)
            })
            .collect();
        remaining.sort();

        assert_eq!(
            remaining,
            [("a", vec!["a1"]), ("b", vec!["b1"]), ("failed", vec!["f1"])]
        );
    }
}
