//! Status overview of the remotes, built from the data that the background tasks collected.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Error};

use proxmox_access_control::CachedUserInfo;
use proxmox_router::{Permission, RpcEnvironment};
use proxmox_schema::api;

use pdm_api_types::remote_updates::RemoteUpdateSummary;
use pdm_api_types::remotes::{Remote, RemoteStatusSummary, UnreachableEndpoint};
use pdm_api_types::resource::RemoteStatus;
use pdm_api_types::{Authid, PRIV_RESOURCE_AUDIT, RemoteMetricCollectionStatus};

use crate::metric_collection;
use crate::remote_cache::RemoteMappingCache;
use crate::remote_updates;

use super::RemoteIterator;

#[api(
    returns: {
        description: "The status of each remote.",
        type: Array,
        items: {
            type: RemoteStatusSummary,
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Only remotes on which the user has `Resource.Audit` are listed.",
    },
)]
/// Get the status of each remote, from the data that was last collected from it.
///
/// The status is based on the last metric collection and the last connection attempt to each
/// configured endpoint. The remotes are not contacted for this.
pub async fn get_remote_status(
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<RemoteStatusSummary>, Error> {
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let remotes: Vec<Remote> = RemoteIterator::new(pdm_config::remotes::instance())?
        .any_privs(&user_info, &auth_id, PRIV_RESOURCE_AUDIT)
        .into_remotes()
        .collect();

    let collection_states: HashMap<String, RemoteMetricCollectionStatus> =
        metric_collection::remote_metric_collection_status()?
            .into_iter()
            .map(|state| (state.remote.clone(), state))
            .collect();
    // The versions are the least important part, so do not fail the whole call without them.
    let updates = remote_updates::get_available_updates_summary()
        .await
        .inspect_err(|err| log::error!("could not read the cached update summary - {err:#}"))
        .unwrap_or_default();
    let mapping = RemoteMappingCache::get();

    Ok(remotes
        .iter()
        .map(|remote| {
            remote_status(
                remote,
                collection_states.get(&remote.id),
                &mapping,
                updates.remotes.get(&remote.id),
            )
        })
        .collect())
}

fn remote_status(
    remote: &Remote,
    collection: Option<&RemoteMetricCollectionStatus>,
    mapping: &RemoteMappingCache,
    updates: Option<&RemoteUpdateSummary>,
) -> RemoteStatusSummary {
    let unreachable_endpoints: Vec<UnreachableEndpoint> = remote
        .nodes
        .iter()
        .filter_map(|node| {
            let error = mapping
                .info_by_hostname(&remote.id, &node.hostname)?
                .unreachable_error()?;
            Some(UnreachableEndpoint {
                hostname: node.hostname.clone(),
                error,
            })
        })
        .collect();

    // Endpoints are checked more often than metrics are collected, so if none of them can be
    // reached, the remote is in error before the next collection fails. A single unreachable
    // endpoint only warrants a warning, as requests fail over to the other ones.
    let all_unreachable =
        !remote.nodes.is_empty() && unreachable_endpoints.len() == remote.nodes.len();
    let status = match collection {
        Some(collection) if collection.error.is_some() => RemoteStatus::Error,
        _ if all_unreachable => RemoteStatus::Error,
        None => RemoteStatus::Unknown,
        Some(_) if !unreachable_endpoints.is_empty() => RemoteStatus::Warning,
        Some(_) => RemoteStatus::Good,
    };

    RemoteStatusSummary {
        status,
        collection: collection.cloned().unwrap_or(RemoteMetricCollectionStatus {
            remote: remote.id.clone(),
            error: None,
            last_collection: None,
        }),
        unreachable_endpoints,
        // A cached summary of another type is left over from a removed remote with the same ID.
        versions: updates
            .filter(|updates| updates.remote_type == remote.ty)
            .map(product_versions)
            .unwrap_or_default(),
    }
}

/// Returns the version of the product package of each node from a remote's update summary.
fn product_versions(updates: &RemoteUpdateSummary) -> BTreeMap<String, String> {
    updates
        .nodes
        .iter()
        .filter_map(|(node, summary)| {
            let version = summary.product_version(updates.remote_type)?;
            Some((node.clone(), version.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use proxmox_schema::property_string::PropertyString;

    use pdm_api_types::remote_updates::{
        NodeUpdateStatus, NodeUpdateSummary, PackageVersion, ProductRepositoryStatus,
        RemoteUpdateStatus,
    };
    use pdm_api_types::remotes::{NodeUrl, RemoteType};

    use crate::remote_cache::{ConnectionState, HostInfo, RemoteMapping};

    use super::*;

    fn remote() -> Remote {
        Remote {
            ty: RemoteType::Pve,
            id: "pve-a".into(),
            nodes: ["one.example", "two.example"]
                .map(|hostname| {
                    PropertyString::new(NodeUrl {
                        hostname: hostname.into(),
                        fingerprint: None,
                    })
                })
                .into(),
            authid: Authid::root_auth_id().clone(),
            token: String::new(),
            web_url: None,
            disable: None,
        }
    }

    fn collection(error: Option<&str>) -> RemoteMetricCollectionStatus {
        RemoteMetricCollectionStatus {
            remote: "pve-a".into(),
            error: error.map(str::to_string),
            last_collection: Some(1000),
        }
    }

    /// A mapping cache in which the given endpoints of `pve-a` failed to connect.
    fn mapping(unreachable: &[&str]) -> RemoteMappingCache {
        let mut entry = RemoteMapping::new(RemoteType::Pve);
        for hostname in ["one.example", "two.example"] {
            let mut info = HostInfo::new(hostname.into());
            if unreachable.contains(&hostname) {
                info.set_reachable(ConnectionState::Unreachable("connection refused".into()));
            }
            entry.hosts.insert(hostname.into(), info);
        }

        let mut mapping = RemoteMappingCache::default();
        mapping.remotes.insert("pve-a".into(), entry);
        mapping
    }

    fn node_summary(versions: &[(&str, &str)]) -> NodeUpdateSummary {
        NodeUpdateSummary {
            number_of_updates: 0,
            last_refresh: 0,
            status: NodeUpdateStatus::Success,
            status_message: None,
            versions: versions
                .iter()
                .map(|(package, version)| PackageVersion {
                    package: package.to_string(),
                    version: version.to_string(),
                })
                .collect(),
            repository_status: ProductRepositoryStatus::Ok,
        }
    }

    #[test]
    fn status_follows_collection_and_endpoints() {
        let remote = remote();

        let status = |collection: Option<RemoteMetricCollectionStatus>, unreachable: &[&str]| {
            remote_status(&remote, collection.as_ref(), &mapping(unreachable), None)
        };

        let never_collected = status(None, &["one.example"]);
        assert!(never_collected.status == RemoteStatus::Unknown);
        assert_eq!(never_collected.collection.last_collection, None);

        let all_endpoints = ["one.example", "two.example"];
        let never_reached = status(None, &all_endpoints);
        assert!(never_reached.status == RemoteStatus::Error);
        let down_since_collection = status(Some(collection(None)), &all_endpoints);
        assert!(down_since_collection.status == RemoteStatus::Error);
        assert_eq!(down_since_collection.collection.error, None);
        assert_eq!(down_since_collection.unreachable_endpoints.len(), 2);

        let good = status(Some(collection(None)), &[]);
        assert!(good.status == RemoteStatus::Good);
        assert!(good.unreachable_endpoints.is_empty());
        assert_eq!(good.collection.last_collection, Some(1000));

        let warning = status(Some(collection(None)), &["two.example"]);
        assert!(warning.status == RemoteStatus::Warning);
        assert_eq!(
            warning.unreachable_endpoints,
            [UnreachableEndpoint {
                hostname: "two.example".into(),
                error: "connection refused".into(),
            }],
        );

        let error = status(Some(collection(Some("timed out"))), &["one.example"]);
        assert!(error.status == RemoteStatus::Error);
        assert_eq!(error.collection.error.as_deref(), Some("timed out"));
        assert_eq!(error.collection.last_collection, Some(1000));
        assert_eq!(error.unreachable_endpoints.len(), 1);
    }

    #[test]
    fn endpoints_missing_from_the_mapping_cache_count_as_reachable() {
        let summary = remote_status(
            &remote(),
            Some(&collection(None)),
            &RemoteMappingCache::default(),
            None,
        );
        assert!(summary.status == RemoteStatus::Good);
    }

    #[test]
    fn versions_come_from_the_product_package_of_each_node() {
        let mut updates = RemoteUpdateSummary {
            nodes: Default::default(),
            remote_type: RemoteType::Pve,
            status: RemoteUpdateStatus::Success,
            status_message: None,
        };
        updates
            .nodes
            .insert("node-b".into(), node_summary(&[("pve-manager", "9.1.2")]));
        updates.nodes.insert(
            "node-a".into(),
            node_summary(&[("proxmox-backup-server", "4.0.1"), ("pve-manager", "9.0.5")]),
        );
        updates.nodes.insert("node-c".into(), node_summary(&[]));
        updates
            .nodes
            .insert("node-d".into(), node_summary(&[("pve-manager", "")]));

        assert_eq!(
            product_versions(&updates),
            BTreeMap::from([
                ("node-a".into(), "9.0.5".into()),
                ("node-b".into(), "9.1.2".into()),
            ]),
        );

        updates.remote_type = RemoteType::Pbs;
        assert_eq!(
            product_versions(&updates),
            BTreeMap::from([("node-a".into(), "4.0.1".into())]),
        );

        // The cached summary of a removed PBS remote does not apply to a PVE remote of that ID.
        let summary = remote_status(
            &remote(),
            None,
            &RemoteMappingCache::default(),
            Some(&updates),
        );
        assert!(summary.versions.is_empty());
    }
}
