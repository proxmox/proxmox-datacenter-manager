use std::collections::{HashMap, HashSet};

use anyhow::{Error, bail, format_err};

use proxmox_router::{Permission, Router};
use proxmox_schema::api;
use proxmox_schema::api_types::NODE_SCHEMA;
use proxmox_subscription::files::update_apt_auth;
use proxmox_subscription::{SubscriptionInfo, SubscriptionStatus};
use proxmox_sys::fs::CreateOptions;

use pdm_api_types::PRIV_SYS_MODIFY;
use pdm_api_types::remotes::RemoteType;
use pdm_api_types::subscription::{
    NodeSubscriptionInfo, PdmSubscriptionInfo, SubscriptionLevel, SubscriptionStatistics,
};

use crate::api::resources::{
    fetch_complete_subscription_info_for_remote, get_subscription_info_for_remote,
};
use crate::context::PdmApplication;
use crate::parallel_fetcher::ParallelFetcher;

const PRODUCT_URL: &str = "https://pdm.proxmox.com/faq.html";
const APT_AUTH_FN: &str = "/etc/apt/auth.conf.d/pdm.conf";
const APT_AUTH_URL: &str = "enterprise.proxmox.com/debian/pdm";

// minimum ratio of nodes with active subscriptions
const SUBSCRIPTION_THRESHOLD: f64 = 0.8;

fn apt_auth_file_opts() -> CreateOptions {
    let mode = nix::sys::stat::Mode::from_bits_truncate(0o0600);
    CreateOptions::new().perm(mode).owner(nix::unistd::ROOT)
}

async fn get_all_subscription_infos(
    app: &PdmApplication,
) -> Result<HashMap<String, (RemoteType, HashMap<String, Option<NodeSubscriptionInfo>>)>, Error> {
    let remotes = crate::api::remotes::RemoteIterator::new(app.remote_config())?.into_remotes();
    let responses = ParallelFetcher::new(app.clone(), ())
        .do_for_all_remotes(remotes, |args| async move {
            get_subscription_info_for_remote(args.pdm_application(), args.remote(), 24 * 60 * 60)
                .await
        })
        .await;

    Ok(responses
        .into_iter()
        .map(|response| {
            let remote_name = response.remote().to_string();
            let remote_type = response.remote_type();
            let info = response.into_data().unwrap_or_else(|err| {
                log::debug!("Failed to get subscription info for remote {remote_name} - {err}");
                HashMap::new()
            });
            (remote_name, (remote_type, info))
        })
        .collect())
}

fn count_subscriptions(
    subscription_infos: &HashMap<
        String,
        (RemoteType, HashMap<String, Option<NodeSubscriptionInfo>>),
    >,
) -> SubscriptionStatistics {
    let mut stats = SubscriptionStatistics::default();
    // make sure that a subscription is never counted twice.
    let mut subscriptions = HashSet::new();

    for (_remote, (_remote_type, remote_infos)) in subscription_infos.iter() {
        if remote_infos.is_empty() {
            // count remotes without info as at least one node
            stats.total_nodes += 1;
            continue;
        }
        for (_node, node_info) in remote_infos.iter() {
            stats.total_nodes += 1;
            if let Some(info) = node_info {
                if let Some(key) = info.key.as_ref() {
                    if info.status == SubscriptionStatus::Active && !subscriptions.contains(key) {
                        subscriptions.insert(key.clone());
                        stats.active_subscriptions += 1;
                        if info.level == SubscriptionLevel::Community {
                            stats.community += 1;
                        }
                    } else if info.status == SubscriptionStatus::Active {
                        // This means we have already seen the same subscription on a "different"
                        // remote's node as an active subscription before. That case can only
                        // really happen, if the same remote is added to PDM multiple times. So
                        // subtract this node from the node total to avoid counting it twice here.
                        stats.total_nodes -= 1;
                    }
                }
            }
        }
    }
    stats
}

fn check_counts(stats: &SubscriptionStatistics) -> Result<(), Error> {
    if stats.total_nodes == 0 {
        bail!("No remotes configured or could not fetch status.");
    }
    let basic_or_higher_ratio =
        (stats.active_subscriptions - stats.community) as f64 / stats.total_nodes as f64;

    if basic_or_higher_ratio >= SUBSCRIPTION_THRESHOLD {
        Ok(())
    } else {
        bail!("Too many remote nodes without active basic or higher subscription!");
    }
}

/// Check whether the remotes are ineligible even if every node with unknown subscription state
/// has a Basic or higher subscription.
///
/// A remote that could not be queried at all has an unknown number of nodes, so the remotes are
/// never definitely ineligible then.
fn definitely_ineligible(
    subscription_infos: &HashMap<
        String,
        (RemoteType, HashMap<String, Option<NodeSubscriptionInfo>>),
    >,
) -> bool {
    let mut stats = count_subscriptions(subscription_infos);
    for (_remote_type, remote_infos) in subscription_infos.values() {
        if remote_infos.is_empty() {
            return false;
        }
        stats.active_subscriptions += remote_infos.values().filter(|info| info.is_none()).count();
    }
    check_counts(&stats).is_err()
}

#[api(
    access: { permission: &Permission::Anybody, },
    input: {
        properties: {
            node: {
                schema: NODE_SCHEMA,
            },
        },
    },
    returns: {
        type: PdmSubscriptionInfo,
    }
)]
/// Return subscription status
pub async fn get_subscription(#[state] app: PdmApplication) -> Result<PdmSubscriptionInfo, Error> {
    let infos = get_all_subscription_infos(&app).await?;

    let statistics = count_subscriptions(&infos);

    let info = if let Err(err) = check_counts(&statistics) {
        SubscriptionInfo {
            status: SubscriptionStatus::Invalid,
            message: Some(format!("{err}")),
            serverid: None,
            url: Some(PRODUCT_URL.into()),
            ..Default::default()
        }
    } else {
        SubscriptionInfo {
            status: SubscriptionStatus::Active,
            url: Some(PRODUCT_URL.into()),
            ..Default::default()
        }
    };

    Ok(PdmSubscriptionInfo { info, statistics })
}

#[api(
    input: {
        properties: {
            node: {
                schema: NODE_SCHEMA,
            },
        },
    },
    protected: true,
    access: {
        permission: &Permission::Privilege(&["system"], PRIV_SYS_MODIFY, false),
    },
)]
/// Update subscription information
pub async fn check_subscription(#[state] app: PdmApplication) -> Result<(), Error> {
    let infos = get_all_subscription_infos(&app).await?;
    let stats = count_subscriptions(&infos);

    if let Err(err) = check_counts(&stats) {
        if definitely_ineligible(&infos) {
            update_apt_auth(APT_AUTH_FN, apt_auth_file_opts(), APT_AUTH_URL, None, None)?;
        } else {
            log::warn!(
                "keeping enterprise repository access, the subscription state of some remotes \
                is unknown"
            );
        }
        log::debug!("failed PDM subscription eligibility check - {err}");
        return Err(err);
    }

    let mut found = false;
    let mut query_error = None;
    'outer: for (remote_name, (remote_type, remote_info)) in infos.iter() {
        if *remote_type != RemoteType::Pve && *remote_type != RemoteType::Pbs {
            log::warn!("skipping unknown remote type {remote_type}");
            continue;
        }
        let mut state_unknown = remote_info.is_empty();
        for (node, node_info) in remote_info.iter() {
            if let Some(info) = node_info {
                if info.status == SubscriptionStatus::Active
                    && info.level >= SubscriptionLevel::Basic
                    && info.key.is_some()
                {
                    // Get fresh subscription info. The cache does not store the serverid, so we
                    // need to fetch it from the remote. This has the upside of always yielding
                    // fresh results.
                    let (remote_config, _digest) = app.remote_config().read()?;
                    let Some(remote) = remote_config.get(remote_name) else {
                        log::debug!(
                            "Remote vanished while updating subscription information \
                            '{remote_name}'."
                        );
                        continue 'outer;
                    };
                    if remote.is_disabled() {
                        continue 'outer;
                    }
                    let node_info =
                        match fetch_complete_subscription_info_for_remote(&app, remote).await {
                            Ok(node_info) => node_info,
                            Err(err) => {
                                let err = format_err!(
                                    "failed to fetch subscription info of remote \
                                    '{remote_name}' - {}",
                                    crate::remote_error::describe_error(&err)
                                );
                                log::warn!("{err}");
                                query_error = Some(err);
                                continue 'outer;
                            }
                        };
                    let Some(info) = node_info.iter().find_map(|(node, val)| {
                        if let Some(info) = val.as_ref() {
                            if info.status == SubscriptionStatus::Active
                                && info.level >= SubscriptionLevel::Basic
                                && info.key.is_some()
                                && info.serverid.is_some()
                            {
                                log::info!(
                                    "Using subscription of node '{node}' of remote '{remote_name}' \
                                    for enterprise repository access"
                                );

                                return Some(info.clone());
                            }
                        }
                        None
                    }) else {
                        if node_info.values().any(Option::is_none) {
                            let err = format_err!(
                                "could not query the subscription of all nodes of remote \
                                '{remote_name}'"
                            );
                            log::warn!("{err}");
                            query_error = Some(err);
                        }
                        log::debug!(
                            "Could not find any eligibile subscription information for remote \
                            '{remote_name}' while updating the subscription information."
                        );
                        continue 'outer;
                    };

                    update_apt_auth(
                        APT_AUTH_FN,
                        apt_auth_file_opts(),
                        APT_AUTH_URL,
                        info.key.clone(),
                        info.serverid.clone(),
                    )?;
                    found = true;
                    break 'outer;
                }
            } else {
                log::debug!("no subscription info found for {node}");
                state_unknown = true;
            }
        }
        // Remotes with an eligible subscription in their cached state were queried above and do
        // not get here.
        if state_unknown {
            query_error = Some(format_err!(
                "could not query the subscription of all nodes of remote '{remote_name}'"
            ));
        }
    }

    if !found {
        // A remote that could not be queried for all of its nodes might hold an eligible
        // subscription, so keep the current repository access until it can be queried again.
        if let Some(err) = query_error {
            return Err(err);
        }
        log::warn!(
            "No valid Basic+ subscription found for configuring enterprise repository access.."
        );
        update_apt_auth(APT_AUTH_FN, apt_auth_file_opts(), APT_AUTH_URL, None, None)?;
    }

    Ok(())
}

pub const ROUTER: Router = Router::new()
    .get(&API_METHOD_GET_SUBSCRIPTION)
    .post(&API_METHOD_CHECK_SUBSCRIPTION);

#[cfg(test)]
mod tests {
    use super::*;

    fn basic_subscription(key: &str) -> Option<NodeSubscriptionInfo> {
        Some(NodeSubscriptionInfo {
            status: SubscriptionStatus::Active,
            key: Some(key.to_string()),
            level: SubscriptionLevel::Basic,
            ..Default::default()
        })
    }

    /// One PVE remote with the given nodes and one PBS remote without subscription.
    fn remotes(
        pve_nodes: Vec<(&str, Option<NodeSubscriptionInfo>)>,
    ) -> HashMap<String, (RemoteType, HashMap<String, Option<NodeSubscriptionInfo>>)> {
        let pve_nodes = pve_nodes
            .into_iter()
            .map(|(node, info)| (node.to_string(), info))
            .collect();
        let pbs_nodes = HashMap::from([(
            "localhost".to_string(),
            Some(NodeSubscriptionInfo::default()),
        )]);
        HashMap::from([
            ("pve".to_string(), (RemoteType::Pve, pve_nodes)),
            ("pbs".to_string(), (RemoteType::Pbs, pbs_nodes)),
        ])
    }

    #[test]
    fn unknown_subscription_state_keeps_repository_access() {
        // A PVE remote that could not be queried at all may have any number of subscribed nodes.
        let infos = remotes(vec![]);
        assert!(check_counts(&count_subscriptions(&infos)).is_err());
        assert!(!definitely_ineligible(&infos));

        // A known node without information would make the remotes eligible if it is subscribed.
        let infos = remotes(vec![
            ("a", basic_subscription("key-a")),
            ("b", basic_subscription("key-b")),
            ("c", basic_subscription("key-c")),
            ("d", None),
        ]);
        assert!(check_counts(&count_subscriptions(&infos)).is_err());
        assert!(!definitely_ineligible(&infos));
    }

    #[test]
    fn known_subscription_state_removes_repository_access() {
        let unsubscribed = || Some(NodeSubscriptionInfo::default());

        let infos = remotes(vec![
            ("a", basic_subscription("key-a")),
            ("b", basic_subscription("key-b")),
            ("c", basic_subscription("key-c")),
            ("d", unsubscribed()),
        ]);
        assert!(check_counts(&count_subscriptions(&infos)).is_err());
        assert!(definitely_ineligible(&infos));

        // A node without information cannot make up for two unsubscribed ones.
        let infos = remotes(vec![
            ("a", basic_subscription("key-a")),
            ("b", basic_subscription("key-b")),
            ("c", None),
            ("d", unsubscribed()),
            ("e", unsubscribed()),
        ]);
        assert!(definitely_ineligible(&infos));
    }
}
