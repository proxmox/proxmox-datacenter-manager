use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, Error};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared, join_all};

use pbs_api_types::{
    DataStoreMountStatus, DataStoreStatusListItem, DatastoreBackendConfig, DatastoreBackendType,
    NodeStatus,
};
use pdm_api_types::remotes::{Remote, RemoteType};
use pdm_api_types::resource::{
    AsResourceView, FailedRemote, NetworkFabricResource, NetworkZoneResource,
    PBS_DATASTORE_HIGH_USAGE_THRESHOLD, PbsDatastoreResource, PbsDatastoreStatus, PbsNodeResource,
    PveLxcResource, PveNetworkResource, PveNodeResource, PveQemuResource, PveStorageResource,
    RemoteInfo, RemoteResources, RemoteStatus, Resource, ResourceType, ResourcesStatus, SdnStatus,
    SearchCategory, TopEntities,
};
use pdm_api_types::subscription::{
    NodeSubscriptionInfo, RemoteSubscriptionState, RemoteSubscriptions, SubscriptionLevel,
};
use pdm_api_types::views::LeaderboardType;
use pdm_api_types::{Authid, CachedLocationInfo, PRIV_RESOURCE_AUDIT, VIEW_ID_SCHEMA};
use pdm_search::{Search, SearchTerm};
use proxmox_access_control::CachedUserInfo;
use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, list_subdirs_api_method,
};
use proxmox_rrd_api_types::RrdTimeframe;
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;
use proxmox_subscription::SubscriptionStatus;
use pve_api_types::{ClusterResource, ClusterResourceNetworkType, ClusterResourceType};
use serde::{Deserialize, Serialize};

use crate::api::remotes::RemoteIterator;
use crate::api_cache::ApiCache;
use crate::context::PdmApplication;
use crate::metric_collection::top_entities;
use crate::{api_cache, connection, remote_error, views};

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    ("list", &Router::new().get(&API_METHOD_GET_RESOURCES)),
    (
        "location-info",
        &Router::new().get(&API_METHOD_GET_LOCATION_INFO)
    ),
    ("status", &Router::new().get(&API_METHOD_GET_STATUS)),
    (
        "top-entities",
        &Router::new().get(&API_METHOD_GET_TOP_ENTITIES)
    ),
    (
        "subscription",
        &Router::new().get(&API_METHOD_GET_SUBSCRIPTION_STATUS)
    ),
]);

fn search_category(term: &SearchTerm) -> Option<Result<SearchCategory, Error>> {
    term.category.as_deref().map(str::parse)
}

fn resource_matches_search_term(
    remote_name: &str,
    remote_type: RemoteType,
    resource: &Resource,
    term: &SearchTerm,
) -> bool {
    match search_category(term) {
        Some(Ok(category)) => resource.as_resource_view().matches_search(
            remote_name,
            remote_type,
            category,
            &term.value,
        ),
        Some(Err(_)) => false,
        None => {
            SearchCategory::Name.matches(resource.name(), &term.value)
                || SearchCategory::Id.matches(&resource.id(), &term.value)
        }
    }
}

fn remote_matches_search_term(
    remote_name: &str,
    remote: &Remote,
    online: Option<bool>,
    term: &SearchTerm,
) -> bool {
    match search_category(term) {
        Some(Ok(category)) => match category {
            SearchCategory::Type => category.matches("remote", &term.value),
            SearchCategory::Name | SearchCategory::Remote | SearchCategory::Id => {
                category.matches(remote_name, &term.value)
            }
            SearchCategory::Status => match online {
                Some(true) => category.matches("online", &term.value),
                Some(false) => category.matches("offline", &term.value),
                None => true,
            },
            SearchCategory::Property => false,
            SearchCategory::Template => false,
            SearchCategory::RemoteType => category.matches(&remote.ty.to_string(), &term.value),
            SearchCategory::NetworkType => false,
            SearchCategory::Node
            | SearchCategory::Tag
            | SearchCategory::Pool
            | SearchCategory::Lock
            | SearchCategory::HaState => false,
        },
        Some(Err(_)) => false,
        None => {
            SearchCategory::Name.matches(remote_name, &term.value)
                || SearchCategory::Type.matches("remote", &term.value)
        }
    }
}

fn remote_type_matches_search_term(remote_type: RemoteType, term: &SearchTerm) -> bool {
    match search_category(term) {
        Some(Ok(category)) => match category {
            SearchCategory::RemoteType => category.matches(&remote_type.to_string(), &term.value),
            _ => true,
        },
        Some(Err(_)) => false,
        None => true,
    }
}

// Transient type for remote resources gathering and filtering on remote properties
pub(crate) struct RemoteWithResources {
    remote_name: String,
    remote: Remote,
    resources: Vec<Resource>,
    error: Option<String>,
}

impl RemoteWithResources {
    /// Limit the resources to those in the view and matching the search.
    ///
    /// Returns false if the remote is not part of the view: none of its resources are in it, and it
    /// is not a failed remote that the view explicitly includes.
    fn filter_resources(
        &mut self,
        view: Option<&views::View>,
        resource_type: Option<ResourceType>,
        search: &Search,
        remotes_only: bool,
    ) -> bool {
        // a remote is part of a view through its resources, so check this before dropping them
        if let Some(view) = view {
            self.resources
                .retain(|resource| view.resource_matches(&self.remote_name, resource));

            if self.resources.is_empty()
                && !(self.error.is_some() && view.is_remote_explicitly_included(&self.remote_name))
            {
                return false;
            }
        }

        if remotes_only {
            self.resources.clear();
        } else if resource_type.is_some() || !search.is_empty() {
            self.resources.retain(|resource| {
                if let Some(resource_type) = resource_type {
                    if resource.resource_type() != resource_type {
                        return false;
                    }
                }

                search.matches(|term| {
                    resource_matches_search_term(&self.remote_name, self.remote.ty, resource, term)
                })
            });
        }

        true
    }
}

impl From<RemoteWithResources> for RemoteResources {
    fn from(val: RemoteWithResources) -> Self {
        RemoteResources {
            remote: val.remote_name,
            resources: val.resources,
            error: val.error,
        }
    }
}

fn check_remote_priv(user_info: &CachedUserInfo, auth_id: &Authid, remote: &str) -> bool {
    user_info
        .check_privs(auth_id, &["resource", remote], PRIV_RESOURCE_AUDIT, false)
        .is_ok()
}

/// When returning true, all remotes are allowed and no per-remote permission check should be
/// necessary
fn check_all_remotes_allowed(
    user_info: &CachedUserInfo,
    auth_id: &Authid,
    view: Option<&str>,
) -> Result<bool, Error> {
    Ok(if let Some(view) = view {
        user_info.check_privs(auth_id, &["view", view], PRIV_RESOURCE_AUDIT, false)?;
        false
    } else {
        user_info
            .check_privs(auth_id, &["resource"], PRIV_RESOURCE_AUDIT, false)
            .is_ok()
    })
}

#[api(
    // FIXME:: see list-like API calls in resource routers, we probably want more fine-grained
    // checks..
    access: {
        permission: &Permission::Anybody,
    },
    input: {
        properties: {
            "max-age": {
                description: "Maximum age (in seconds) of cached remote resources. While \
                    refreshing a remote takes longer than a few seconds, its older resources \
                    are returned, unless this is 0.",
                // TODO: What is a sensible default max-age?
                default: 30,
                optional: true,
            },
            "search": {
                description: "Search terms to filter resources and remotes by, separated by \
                    spaces. A term is either a value matched against names and IDs, or \
                    `category:value` with one of the categories `type`, `network-type`, `name`, \
                    `id`, `status`, `template`, `remote`, `remote-type`, `property`, `node`, \
                    `tag`, `pool`, `lock` (config lock), `ha` (HA state) or `view`. The values \
                    of `name`, `id`, `remote`, `node`, `tag` and `pool` match as a substring, \
                    those of `type`, `network-type`, `status`, `lock` and `ha` as a prefix, both \
                    ignoring case. Terms prefixed with `+` must all match. If there are terms \
                    without the prefix, at least one of them must match too. A `view:<id>` term \
                    limits the results to that view like the `view` parameter; only one view \
                    can be selected.",
                optional: true,
            },
            "resource-type": {
                type: ResourceType,
                optional: true,
            },
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
        }
    },
    returns: {
        description: "Array of resources, grouped by remote",
        type: Array,
        items: {
            type: RemoteResources,
        }
    },
)]
/// List all resources from remote nodes.
pub async fn get_resources(
    max_age: u64,
    resource_type: Option<ResourceType>,
    search: Option<String>,
    view: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<RemoteResources>, Error> {
    let remotes_with_resources = get_resources_impl(
        max_age,
        search,
        resource_type,
        view.as_deref(),
        Some(rpcenv),
    )
    .await?;
    let resources = remotes_with_resources.into_iter().map(Into::into).collect();
    Ok(resources)
}

// helper to determine if the combination of search terms requires the results
// to be remotes, so we can skip looking at resources
fn is_remotes_only(filters: &Search) -> bool {
    let mut is_required = false;
    let mut optional_matches = 0;
    let mut optional_terms = 0;
    filters.matches(|term| {
        if term.is_optional() {
            optional_terms += 1;
        }
        match search_category(term) {
            Some(Ok(SearchCategory::Type))
                if SearchCategory::Type.matches("remote", &term.value) =>
            {
                if !term.is_optional() {
                    is_required = true;
                } else {
                    optional_matches += 1;
                }
            }
            _ => {}
        }
        // search is short-circuited, so to iterate over all, return true on required and false on optional
        !term.is_optional()
    });

    is_required || (optional_matches > 0 && optional_matches == optional_terms)
}

/// Remove the `view:` terms from the search and return the view to limit the results to.
fn take_view_from_search(view: Option<&str>, search: &mut Search) -> Result<Option<String>, Error> {
    let mut selected = view.map(String::from);

    for term in search.take_category("view") {
        match &selected {
            Some(view) if *view != term.value => {
                http_bail!(BAD_REQUEST, "cannot filter by more than one view");
            }
            Some(_) => (),
            None => selected = Some(term.value),
        }
    }

    Ok(selected)
}

// called from resource_cache where no RPCEnvironment is initialized..
pub(crate) async fn get_resources_impl(
    max_age: u64,
    search: Option<String>,
    resource_type: Option<ResourceType>,
    view: Option<&str>,
    rpcenv: Option<&mut dyn RpcEnvironment>,
) -> Result<Vec<RemoteWithResources>, Error> {
    let mut filters = search.map(Search::from).unwrap_or_default();
    // a view from the search must pass the same permission check as the view parameter
    let view = take_view_from_search(view, &mut filters)?;
    let view = view.as_deref();

    let user_info = CachedUserInfo::new()?;
    let mut opt_auth_id = None;
    if let Some(ref rpcenv) = rpcenv {
        let auth_id: Authid = rpcenv
            .get_auth_id()
            .context("no authid available")?
            .parse()?;

        // NOTE: Assumption is that the regular permission check is completely replaced by a check
        // on the view ACL object *if* a view is selected.
        if let Some(view) = &view {
            user_info.check_privs(&auth_id, &["view", view], PRIV_RESOURCE_AUDIT, false)?;
        } else if !user_info.any_privs_below(&auth_id, &["resource"], PRIV_RESOURCE_AUDIT)? {
            http_bail!(FORBIDDEN, "user has no access to resources");
        }

        opt_auth_id = Some(auth_id);
    }

    let (remotes_config, _) = pdm_config::remotes::config()?;
    let mut join_handles = Vec::new();

    let view = views::get_optional_view(view)?;

    let remotes_only = is_remotes_only(&filters);

    for (remote_name, remote) in RemoteIterator::from_config(remotes_config) {
        if let Some(view) = &view {
            if view.can_skip_remote(&remote_name) {
                continue;
            }
        } else if let Some(ref auth_id) = opt_auth_id {
            let remote_privs = user_info.lookup_privs(auth_id, &["resource", &remote_name]);
            if remote_privs & PRIV_RESOURCE_AUDIT == 0 {
                continue;
            }
        }

        if !filters.matches(|term| remote_type_matches_search_term(remote.ty, term)) {
            continue;
        }

        if remotes_only
            && !filters
                .matches(|term| remote_matches_search_term(&remote_name, &remote, None, term))
        {
            continue;
        }
        let filter = filters.clone();
        let view = view.clone();
        let handle = tokio::spawn(async move {
            let (resources, error) = match get_resources_for_remote(&remote, max_age).await {
                Ok(resources) => (resources, None),
                Err(error) => {
                    tracing::debug!("failed to get resources from remote - {error}");
                    (Vec::new(), Some(error))
                }
            };

            let mut remote_with_resources = RemoteWithResources {
                remote_name,
                remote,
                resources,
                error,
            };
            remote_with_resources
                .filter_resources(view.as_ref(), resource_type, &filter, remotes_only)
                .then_some(remote_with_resources)
        });

        join_handles.push(handle);
    }

    let mut remote_resources = Vec::new();
    for handle in join_handles {
        let Some(remote_with_resources) = handle.await? else {
            continue;
        };

        if filters.is_empty()
            || !remote_with_resources.resources.is_empty()
            || filters.matches(|filter| {
                remote_matches_search_term(
                    &remote_with_resources.remote_name,
                    &remote_with_resources.remote,
                    Some(remote_with_resources.error.is_none()),
                    filter,
                )
            })
        {
            remote_resources.push(remote_with_resources);
        }
    }

    Ok(remote_resources)
}

#[api(
    // FIXME:: see list-like API calls in resource routers..
    access: {
        permission: &Permission::Anybody,
    },
    input: {
        properties: {
            "max-age": {
                description: "Maximum age (in seconds) of cached remote resources. While \
                    refreshing a remote takes longer than a few seconds, its older resources \
                    are returned, unless this is 0.",
                // TODO: What is a sensible default max-age?
                default: 30,
                optional: true,
            },
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
        }
    },
    returns: { type: ResourcesStatus },
)]
/// Return the amount of configured/seen resources by type
pub async fn get_status(
    max_age: u64,
    view: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<ResourcesStatus, Error> {
    let remotes_with_resources =
        get_resources_impl(max_age, None, None, view.as_deref(), Some(rpcenv)).await?;
    let mut counts = ResourcesStatus::default();
    let mut pve_cpu_allocated = 0.0;
    for remote_with_resources in remotes_with_resources {
        if let Some(err) = &remote_with_resources.error {
            counts.failed_remotes += 1;
            counts.failed_remotes_list.push(FailedRemote {
                name: remote_with_resources.remote_name.clone(),
                error: err.to_string(),
                remote_type: remote_with_resources.remote.ty,
            });
        } else {
            counts.remotes += 1;
        }

        let mut remote_status = if remote_with_resources.error.is_some() {
            RemoteStatus::Error
        } else {
            RemoteStatus::Good
        };
        let mut remote_messages = match remote_with_resources.error {
            Some(error) => vec![error],
            None => Vec::new(),
        };

        let mut seen_storages = HashSet::new();
        for resource in remote_with_resources.resources {
            match resource {
                Resource::PveStorage(r) => match r.status.as_str() {
                    // Entries for nodes without current data, like offline ones, have no usage, so
                    // a shared storage must be counted from one of its available entries.
                    "available" => {
                        counts.storages.available += 1;
                        if !r.shared || seen_storages.insert(r.storage) {
                            counts.pve_storage_stats.total += r.maxdisk;
                            counts.pve_storage_stats.used += r.disk;
                            counts.pve_storage_stats.avail += r.maxdisk.saturating_sub(r.disk);
                        }
                    }
                    _ => counts.storages.unknown += 1,
                },
                Resource::PveQemu(r) => match r.status.as_str() {
                    _ if r.template => counts.qemu.template += 1,
                    "running" => {
                        counts.qemu.running += 1;
                        pve_cpu_allocated += r.maxcpu;
                    }
                    "stopped" => counts.qemu.stopped += 1,
                    _ => counts.qemu.unknown += 1,
                },
                Resource::PveLxc(r) => match r.status.as_str() {
                    _ if r.template => counts.lxc.template += 1,
                    "running" => {
                        counts.lxc.running += 1;
                        pve_cpu_allocated += r.maxcpu;
                    }
                    "stopped" => counts.lxc.stopped += 1,
                    _ => counts.lxc.unknown += 1,
                },
                Resource::PveNode(r) => {
                    match r.status.as_str() {
                        "online" => counts.pve_nodes.online += 1,
                        "offline" => {
                            if remote_status == RemoteStatus::Good {
                                remote_status = RemoteStatus::Warning;
                            }
                            remote_messages.push(format!("Node '{}' is offline", r.node));
                            counts.pve_nodes.offline += 1
                        }
                        _ => counts.pve_nodes.unknown += 1,
                    }
                    counts.pve_cpu_stats.used += r.cpu * r.maxcpu;
                    counts.pve_cpu_stats.max += r.maxcpu;

                    counts.pve_memory_stats.total += r.maxmem;
                    counts.pve_memory_stats.used += r.mem;
                    counts.pve_memory_stats.avail += r.maxmem.saturating_sub(r.mem);
                }
                Resource::PveNetwork(r) => {
                    if let PveNetworkResource::Zone(zone) = r {
                        match zone.status() {
                            SdnStatus::Available => {
                                counts.sdn_zones.available += 1;
                            }
                            SdnStatus::Error => {
                                if remote_status == RemoteStatus::Good {
                                    remote_status = RemoteStatus::Warning;
                                }
                                remote_messages
                                    .push(format!("SDN zone '{}' has an error", zone.network));
                                counts.sdn_zones.error += 1;
                            }
                            SdnStatus::Pending => {
                                counts.sdn_zones.pending += 1;
                            }
                            SdnStatus::Unknown => {
                                counts.sdn_zones.unknown += 1;
                            }
                        }
                    }
                }
                Resource::PbsNode(r) => {
                    counts.pbs_nodes.online += 1;

                    counts.pbs_cpu_stats.used += r.cpu * r.maxcpu;
                    counts.pbs_cpu_stats.max += r.maxcpu;

                    counts.pbs_memory_stats.total += r.maxmem;
                    counts.pbs_memory_stats.used += r.mem;
                    counts.pbs_memory_stats.avail += r.maxmem.saturating_sub(r.mem);
                }
                Resource::PbsDatastore(r) => {
                    match r.status() {
                        PbsDatastoreStatus::Online => counts.pbs_datastores.online += 1,
                        PbsDatastoreStatus::UnderMaintenance => {
                            *counts
                                .pbs_datastores
                                .under_maintenance
                                .get_or_insert_default() += 1;
                        }
                        PbsDatastoreStatus::NotMounted => {
                            *counts.pbs_datastores.not_mounted.get_or_insert_default() += 1;
                        }
                        PbsDatastoreStatus::Error => {
                            if remote_status == RemoteStatus::Good {
                                remote_status = RemoteStatus::Warning;
                            }
                            remote_messages.push(format!(
                                "Datastore '{}' has an error - {}",
                                r.name,
                                r.error.as_deref().unwrap_or_default(),
                            ));
                            *counts.pbs_datastores.error.get_or_insert_default() += 1;
                        }
                    }
                    if r.usable_usage() > PBS_DATASTORE_HIGH_USAGE_THRESHOLD {
                        *counts.pbs_datastores.high_usage.get_or_insert_default() += 1;
                    }
                    if r.backing_device.is_some() {
                        *counts.pbs_datastores.removable.get_or_insert_default() += 1;
                    }
                    match r.backend_type.as_deref() {
                        Some("s3") => {
                            *counts.pbs_datastores.s3_backend.get_or_insert_default() += 1;
                        }
                        Some("unknown") => {
                            *counts.pbs_datastores.unknown.get_or_insert_default() += 1;
                        }
                        _ => (),
                    }

                    counts.pbs_storage_stats.total += r.maxdisk;
                    counts.pbs_storage_stats.used += r.disk;
                    counts.pbs_storage_stats.avail += r.maxdisk.saturating_sub(r.disk);
                }
            }
        }

        counts.remote_list.push(RemoteInfo {
            name: remote_with_resources.remote_name,
            ty: remote_with_resources.remote.ty,
            status: remote_status,
            messages: remote_messages,
        });
    }

    counts.pve_cpu_stats.allocated = Some(pve_cpu_allocated);

    Ok(counts)
}

#[api(
    access: { permission: &Permission::Anybody, },
    input: {
        properties: {
            "max-age": {
                description: "Maximum age (in seconds) of cached remote subscription state.",
                // long default to not query it too often
                default: 24*60*60,
                optional: true,
            },
            verbose: {
                type: bool,
                optional: true,
                default: false,
                description: "If true, includes subscription information per node. Subscription \
                    keys are only included with the `Resource.Audit` privilege on \
                    `/resource/{remote}`.",
            },
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
        },
    },
    returns: {
        description: "Subscription state for each remote.",
        type: Array,
        items: {
            type: RemoteSubscriptions,
        }
    },
)]
/// Returns the subscription status of the remotes
pub async fn get_subscription_status(
    max_age: u64,
    verbose: bool,
    view: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<Vec<RemoteSubscriptions>, Error> {
    let remotes = RemoteIterator::new(app.remote_config())?;

    let mut futures = Vec::new();

    let auth_id = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let allow_all = check_all_remotes_allowed(&user_info, &auth_id, view.as_deref())?;

    let view = views::get_optional_view(view.as_deref())?;

    for (remote_name, remote) in remotes {
        if let Some(view) = &view {
            if view.can_skip_remote(&remote_name) {
                continue;
            }
        } else if !allow_all && !check_remote_priv(&user_info, &auth_id, &remote_name) {
            continue;
        }

        let view = view.clone();
        let app_clone = app.clone();
        // a view grants access to its resources, but not to the keys of their remotes
        let show_keys = check_remote_priv(&user_info, &auth_id, &remote_name);

        let future = async move {
            let (node_status, error) =
                match get_subscription_info_for_remote(&app_clone, &remote, max_age).await {
                    Ok(mut node_status) => {
                        node_status.retain(|node, _| {
                            if let Some(view) = &view {
                                view.is_node_included(&remote.id, node)
                            } else {
                                true
                            }
                        });
                        if !show_keys {
                            for info in node_status.values_mut().flatten() {
                                info.key = None;
                            }
                        }
                        (Some(node_status), None)
                    }
                    Err(error) => (None, Some(remote_error::describe_error(&error))),
                };

            if let Some(view) = view {
                if error.is_some() && !view.is_remote_explicitly_included(&remote.id) {
                    // Don't leak the existence of failed remotes unless they were explicitly
                    // pulled in by a `include remote:<id>` rule.
                    return None;
                }
            }

            let state = if let Some(node_status) = &node_status {
                if node_status.is_empty() {
                    return None;
                }

                map_node_subscription_list_to_state(node_status)
            } else {
                RemoteSubscriptionState::Unknown
            };

            Some(RemoteSubscriptions {
                remote: remote_name,
                error,
                state,
                node_status: if verbose { node_status } else { None },
            })
        };

        futures.push(future);
    }

    let status = join_all(futures).await.into_iter().flatten().collect();

    Ok(status)
}

// FIXME: make timeframe and count parameters?
#[api(
    input: {
        properties: {
            "timeframe": {
                type: RrdTimeframe,
                optional: true,
            },
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
            "leaderboard-type": {
                type: Array,
                description: "Only calculate these lists. Without it, guest-cpu, node-cpu and \
                    node-memory are calculated.",
                items: {
                    type: LeaderboardType,
                },
                optional: true,
            },
        }
    },
    access: {
        permission: &Permission::Anybody,
        description: "The user needs to have at least `Resource.Audit` on one resources under `/resource`.
        Only resources for which the user has `Resource.Audit` on `/resource/{remote_name}` will be
        considered when calculating the top entities."
    },
    returns: { type: TopEntities }
)]
/// Returns the top X entities regarding the chosen type
fn get_top_entities(
    timeframe: Option<RrdTimeframe>,
    view: Option<String>,
    leaderboard_type: Option<Vec<LeaderboardType>>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<TopEntities, Error> {
    let user_info = CachedUserInfo::new()?;
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    if let Some(view) = &view {
        user_info.check_privs(&auth_id, &["view", view], PRIV_RESOURCE_AUDIT, false)?;
    } else if !user_info.any_privs_below(&auth_id, &["resource"], PRIV_RESOURCE_AUDIT)? {
        http_bail!(FORBIDDEN, "user has no access to resources");
    }

    let view = views::get_optional_view(view.as_deref())?;

    let (remotes_config, _) = pdm_config::remotes::config()?;

    let check_remote_privs = |remote_name: &str| {
        if let Some(view) = &view {
            // if `include-remote` or `exclude-remote` are used we can limit the
            // number of remotes to check.
            !view.can_skip_remote(remote_name)
        } else {
            user_info.lookup_privs(&auth_id, &["resource", remote_name]) & PRIV_RESOURCE_AUDIT != 0
        }
    };

    let is_resource_included = |remote: &str, resource: &Resource| {
        if let Some(view) = &view {
            view.resource_matches(remote, resource)
        } else {
            true
        }
    };

    let timeframe = timeframe.unwrap_or(RrdTimeframe::Day);
    let res = top_entities::calculate_top(
        &remotes_config,
        timeframe,
        10,
        leaderboard_type
            .as_deref()
            .unwrap_or(LeaderboardType::DEFAULT_LISTS),
        check_remote_privs,
        is_resource_included,
    );

    Ok(res)
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedSubscriptionState {
    node_info: HashMap<String, Option<NodeSubscriptionInfo>>,
}

/// Get the subscription state for a given remote.
///
/// If recent enough cached data is available, it is returned
/// instead of calling out to the remote.
pub async fn get_subscription_info_for_remote(
    app: &PdmApplication,
    remote: &Remote,
    max_age: u64,
) -> Result<HashMap<String, Option<NodeSubscriptionInfo>>, Error> {
    connection::ensure_remote_enabled(remote)?;
    if let Some(cached_subscription) =
        get_cached_subscription_info(app.api_cache(), &remote.id, max_age).await?
    {
        Ok(cached_subscription.node_info)
    } else {
        let node_info = fetch_remote_subscription_info(app, remote).await?;
        let now = proxmox_time::epoch_i64();

        if let Some(existing_state) =
            update_cached_subscription_info(app.api_cache(), &remote.id, node_info.clone(), now)
                .await?
        {
            // Somebody else updated the cache while we performed the API request,
            // return the more recent data instead of the data we just fetched.
            return Ok(existing_state.node_info);
        }
        Ok(node_info)
    }
}

/// Always fetches fresh complete subscription information for a remote.
///
/// The cache will be updated, but never read from. This guarantees that the `serverid` is set, as
/// it cannot be stored in the cache.
pub async fn fetch_complete_subscription_info_for_remote(
    app: &PdmApplication,
    remote: &Remote,
) -> Result<HashMap<String, Option<NodeSubscriptionInfo>>, Error> {
    let node_info = fetch_remote_subscription_info(app, remote).await?;
    let now = proxmox_time::epoch_i64();
    let _ = update_cached_subscription_info(app.api_cache(), &remote.id, node_info.clone(), now)
        .await?;
    Ok(node_info)
}

const SUBSCRIPTION_STATE_CACHE_KEY: &str = "subscription-state";

async fn get_cached_subscription_info(
    api_cache: &ApiCache,
    remote: &str,
    max_age: u64,
) -> Result<Option<CachedSubscriptionState>, Error> {
    let cache = api_cache.read_remote(remote).await?;
    let subscription_state = cache
        .get_with_max_age(SUBSCRIPTION_STATE_CACHE_KEY, max_age as i64)
        .await
        .inspect_err(|err| log::error!("could not read subscription-state from API cache: {err}"))
        .ok()
        .flatten();

    Ok(subscription_state)
}

/// Drop the cached subscription state for a remote, forcing the next read to refetch.
pub async fn invalidate_subscription_info_for_remote(api_cache: &ApiCache, remote_id: &str) {
    let cache = match api_cache.write_remote(remote_id).await {
        Ok(cache) => cache,
        Err(err) => {
            log::error!("could not open API cache for {remote_id}: {err}");
            return;
        }
    };
    if let Err(err) = cache.remove(SUBSCRIPTION_STATE_CACHE_KEY).await {
        log::error!("could not invalidate subscription-state cache for {remote_id}: {err}");
    }
}

/// Update cached subscription data.
///
/// If the cache already contains more recent data, this function returns the already
/// stored state as `Ok(Some(state))`. If the data that was passed in replaced the cache
/// entry, `Ok(None)` is returned.
async fn update_cached_subscription_info(
    api_cache: &ApiCache,
    remote: &str,
    node_info: HashMap<String, Option<NodeSubscriptionInfo>>,
    now: i64,
) -> Result<Option<CachedSubscriptionState>, Error> {
    let cache = api_cache.write_remote(remote).await?;

    Ok(cache
        .set_if_newer_with_timestamp(
            SUBSCRIPTION_STATE_CACHE_KEY,
            CachedSubscriptionState { node_info },
            now,
        )
        .await?)
}

/// Maps a list of node subscription infos into a single [`RemoteSubscriptionState`]
///
/// Unavailable subscription infos should be represented as `None`
fn map_node_subscription_list_to_state(
    infos: &HashMap<String, Option<NodeSubscriptionInfo>>,
) -> RemoteSubscriptionState {
    let levels: Vec<SubscriptionLevel> = infos
        .values()
        .map(|info| match info {
            Some(info) => match info.status {
                SubscriptionStatus::New | SubscriptionStatus::Active => info.level,
                _ => SubscriptionLevel::None,
            },
            None => SubscriptionLevel::Unknown,
        })
        // nodes with an unknown level, for example unreachable ones, do not affect the state
        .filter(|level| *level != SubscriptionLevel::Unknown)
        .collect();

    let minimum = levels
        .iter()
        .min()
        .copied()
        .unwrap_or(SubscriptionLevel::Unknown);
    let mixed = levels.iter().any(|level| *level != minimum);

    match (minimum, mixed) {
        (SubscriptionLevel::None, _) => RemoteSubscriptionState::None,
        (SubscriptionLevel::Unknown, _) => RemoteSubscriptionState::Unknown,
        (_, true) => RemoteSubscriptionState::Mixed,
        (_, false) => RemoteSubscriptionState::Active,
    }
}

/// Fetch remote resources and map to pdm-native data types.
async fn fetch_remote_subscription_info(
    app: &PdmApplication,
    remote: &Remote,
) -> Result<HashMap<String, Option<NodeSubscriptionInfo>>, Error> {
    let mut list = HashMap::new();
    match remote.ty {
        RemoteType::Pve => {
            let client = app.client_factory().make_pve_client(remote)?;

            let nodes = client.list_nodes().await?;
            let mut futures = Vec::with_capacity(nodes.len());
            for node in nodes.iter() {
                let sub_fut = client.get_subscription(&node.node).map(|res| res.ok());
                // PVE's subscription endpoint only returns `sockets` once a key is registered, so
                // auto-assign needs a separate hardware-socket source for un-subscribed nodes.
                let status_fut = client.node_status(&node.node).map(|res| res.ok());
                let node_name = node.node.clone();
                futures.push(async move {
                    let (sub, status) = futures::future::join(sub_fut, status_fut).await;
                    (node_name, sub, status)
                });
            }

            for (node_name, remote_info, node_status) in join_all(futures).await {
                let hw_sockets = node_status.map(|s| s.cpuinfo.sockets);
                list.insert(
                    node_name,
                    remote_info.map(|info| {
                        let status = serde_json::to_value(info.status)
                            .map(|status| serde_json::from_value(status).unwrap_or_default())
                            .unwrap_or_default();
                        NodeSubscriptionInfo {
                            status,
                            sockets: info.sockets.or(hw_sockets),
                            key: info.key,
                            serverid: info.serverid,
                            level: info
                                .level
                                .and_then(|level| level.parse().ok())
                                .unwrap_or_default(),
                            check_time: info.checktime,
                            next_due_date: info.nextduedate,
                        }
                    }),
                );
            }
        }
        RemoteType::Pbs => {
            let client = app.client_factory().make_pbs_client(remote)?;

            let info = client.get_subscription().await?;
            let level = SubscriptionLevel::from_key(info.key.as_deref());
            let info = NodeSubscriptionInfo {
                status: info.status,
                sockets: None,
                key: info.key,
                level,
                serverid: info.serverid,
                check_time: info.checktime,
                next_due_date: info.nextduedate,
            };

            list.insert("localhost".to_string(), Some(info));
        }
    };

    Ok(list)
}

#[derive(Clone, Serialize, Deserialize)]
/// Per-remote entry in the resource cache.
pub struct CachedResources {
    /// Resources for this remote.
    pub resources: Vec<Resource>,
    /// Unix timestamp at which the list of resources was polled.
    pub timestamp: i64,
}

/// How long a request waits for the resources of a remote whose cached ones are too old.
///
/// The refresh goes on in the background, so that a remote that does not answer cannot hold up
/// the requests for all remotes until its connection times out.
const RESOURCES_WAIT: Duration = Duration::from_secs(5);

type ResourcesRefreshResult = Result<Arc<Vec<Resource>>, String>;
type SharedResourcesRefresh = Shared<BoxFuture<'static, ResourcesRefreshResult>>;

/// The refresh of the resources of a remote, which all requests for them share.
///
/// The running refresh and the last failure belong to the configuration of the remote they were
/// started with, so that they never answer for an edited or replaced remote with the same ID.
#[derive(Default)]
struct ResourcesRefresh {
    running: Option<(u64, Remote, SharedResourcesRefresh)>,
    /// Why the last refresh failed, until one succeeds.
    failed: Option<(Remote, String)>,
}

static RESOURCES_REFRESHES: LazyLock<Mutex<HashMap<String, ResourcesRefresh>>> =
    LazyLock::new(Default::default);

/// Identifies a refresh, so that one that got replaced does not record its outcome.
static NEXT_RESOURCES_REFRESH: AtomicU64 = AtomicU64::new(0);

/// Returns why the last refresh of the resources of the remote failed, if it did.
fn failed_resources_refresh(remote: &Remote) -> Option<String> {
    let refreshes = RESOURCES_REFRESHES.lock().unwrap();
    match &refreshes.get(&remote.id)?.failed {
        Some((failed_for, err)) if failed_for == remote => Some(err.clone()),
        _ => None,
    }
}

/// Start refreshing the resources of a remote with `fetch`, unless a refresh is running already.
fn refresh_resources<F, Fut>(remote: &Remote, fetch: F) -> SharedResourcesRefresh
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Vec<Resource>, Error>> + Send + 'static,
{
    let mut refreshes = RESOURCES_REFRESHES.lock().unwrap();
    let state = refreshes.entry(remote.id.clone()).or_default();
    if let Some((_, started_for, running)) = &state.running {
        if started_for == remote {
            return running.clone();
        }
    }

    let refresh = NEXT_RESOURCES_REFRESH.fetch_add(1, Ordering::Relaxed);
    let fetch = fetch();
    let refreshed = remote.clone();
    let task = tokio::spawn(async move {
        // a panicking fetch must not leave the refresh marked as running for good
        let result = std::panic::AssertUnwindSafe(fetch)
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(anyhow::format_err!("refreshing the resources panicked")))
            .map(Arc::new)
            .map_err(|err| remote_error::describe_error(&err));

        let mut refreshes = RESOURCES_REFRESHES.lock().unwrap();
        let current = refreshes
            .get(&refreshed.id)
            .and_then(|state| state.running.as_ref())
            .is_some_and(|(running, ..)| *running == refresh);
        if current {
            match &result {
                Ok(_) => {
                    refreshes.remove(&refreshed.id);
                }
                Err(err) => {
                    let state = refreshes.entry(refreshed.id.clone()).or_default();
                    state.running = None;
                    state.failed = Some((refreshed, err.clone()));
                }
            }
        }
        result
    });
    let running = async move {
        task.await
            .unwrap_or_else(|err| Err(format!("refreshing the resources failed - {err}")))
    }
    .boxed()
    .shared();
    state.running = Some((refresh, remote.clone(), running.clone()));
    running
}

/// Fetch the resources of a remote and store them in the cache.
async fn fetch_and_cache_resources(remote: Remote) -> Result<Vec<Resource>, Error> {
    let resources = fetch_remote_resource(&remote).await?;
    let now = proxmox_time::epoch_i64();

    if let Some(existing_state) =
        update_cached_resources(&remote.id, resources.clone(), now).await?
    {
        // Somebody else updated the cache while we performed the API request,
        // return the more recent data instead of the data we just fetched.
        return Ok(existing_state.resources);
    }
    Ok(resources)
}

/// Whether cached resources are younger than `max_age`, the same way the cache judges it.
fn resources_are_fresh(cached: &CachedResources, max_age: u64) -> bool {
    let age = proxmox_time::epoch_i64() - cached.timestamp;
    max_age > 0 && age >= 0 && (age as u64) < max_age
}

/// Get resources for a given remote.
///
/// If recent enough cached data is available, it is returned instead of calling out to the
/// remote. Otherwise the resources are refreshed, but waited for at most [`RESOURCES_WAIT`]. A
/// remote whose last refresh failed gets that error right away, also if its cached resources are
/// recent, while the refresh is tried again. A remote that takes longer gets its cached resources
/// until the refresh is done, except for a `max_age` of 0, which asks for current ones.
pub(crate) async fn get_resources_for_remote(
    remote: &Remote,
    max_age: u64,
) -> Result<Vec<Resource>, String> {
    // read once for both answers, as a read waits for writers of the cache
    let cached = get_cached_resources(&remote.id, i64::MAX as u64)
        .await
        .map_err(|err| remote_error::describe_error(&err))?;
    let failed = failed_resources_refresh(remote);
    let cached = match cached {
        Some(cached) if failed.is_none() && resources_are_fresh(&cached, max_age) => {
            return Ok(cached.resources);
        }
        cached => cached,
    };

    let refresh = refresh_resources(remote, || fetch_and_cache_resources(remote.clone()));
    if let Some(err) = failed {
        return Err(err);
    }
    match tokio::time::timeout(RESOURCES_WAIT, refresh).await {
        Ok(result) => result.map(|resources| Vec::clone(&resources)),
        Err(_) => {
            if let Some(err) = failed_resources_refresh(remote) {
                return Err(err);
            }
            match cached {
                Some(cached) if max_age > 0 => Ok(cached.resources),
                _ => Err(format!(
                    "loading the resources of remote '{}' takes longer than {} seconds",
                    remote.id,
                    RESOURCES_WAIT.as_secs()
                )),
            }
        }
    }
}

/// Fetch the resources of a remote in the background and replace its cached ones, for a change
/// made through PDM to show in the resource lists with their next load rather than once the cache
/// expires. Coalesced per remote through [`refresh_resources`].
pub(crate) fn refresh_cached_resources(remote: &Remote) {
    std::mem::drop(refresh_resources(remote, || {
        fetch_and_cache_resources(remote.clone())
    }));
}

const REMOTE_RESOURCES_CACHE_KEY: &str = "resources";

/// Read cached resource data from the cache
async fn get_cached_resources(
    remote: &str,
    max_age: u64,
) -> Result<Option<CachedResources>, Error> {
    let cache = api_cache::read_remote(remote).await?;
    let resources = cache
        .get_with_max_age(REMOTE_RESOURCES_CACHE_KEY, max_age as i64)
        .await
        .inspect_err(|err| {
            log::error!(
                "could not read remote resources for remote '{remote}' from API cache: {err}"
            )
        })
        .ok()
        .flatten();

    Ok(resources)
}

/// Read cached resource data from the cache (blocking).
pub fn get_cached_resources_blocking(
    remote: &str,
    max_age: u64,
) -> Result<Option<CachedResources>, Error> {
    let cache = api_cache::read_remote_blocking(remote)?;
    let resources = cache
        .get_with_max_age(REMOTE_RESOURCES_CACHE_KEY, max_age as i64)
        .inspect_err(|err| {
            log::error!(
                "could not read remote resources for remote '{remote}' from API cache: {err}"
            )
        })
        .ok()
        .flatten();

    Ok(resources)
}

/// Update cached resource data.
///
/// If the cache already contains more recent data, this function returns the already
/// stored state as `Ok(Some(state))`. If the data that was passed in replaced the cache
/// entry, `Ok(None)` is returned.
async fn update_cached_resources(
    remote: &str,
    resources: Vec<Resource>,
    now: i64,
) -> Result<Option<CachedResources>, Error> {
    let cache = api_cache::write_remote(remote).await?;

    Ok(cache
        .set_if_newer_with_timestamp(
            REMOTE_RESOURCES_CACHE_KEY,
            CachedResources {
                resources,
                timestamp: now,
            },
            now,
        )
        .await?)
}

/// Fetch remote resources and map to pdm-native data types.
async fn fetch_remote_resource(remote: &Remote) -> Result<Vec<Resource>, Error> {
    let mut resources = Vec::new();
    let remote_name = remote.id.to_owned();

    match remote.ty {
        RemoteType::Pve => {
            let client = connection::make_pve_client(remote)?;

            let cluster_resources = client.cluster_resources(None).await?;

            for resource in cluster_resources {
                if let Some(r) = map_pve_resource(&remote_name, resource) {
                    resources.push(r);
                }
            }
        }
        RemoteType::Pbs => {
            let client = connection::make_pbs_client(remote)?;

            let status = client.node_status().await?;
            resources.push(map_pbs_node_status(&remote_name, status));

            let datastores = client.list_datastores().await?;
            let datastore_map: HashMap<String, pbs_api_types::DataStoreConfig> = datastores
                .into_iter()
                .map(|store| (store.name.clone(), store))
                .collect();

            for datastore_usage in client.datastore_usage().await? {
                resources.push(map_pbs_datastore_status(
                    &remote_name,
                    datastore_usage,
                    &datastore_map,
                ));
            }
        }
    }

    Ok(resources)
}

pub(super) fn map_pve_node(remote: &str, resource: ClusterResource) -> Option<PveNodeResource> {
    match resource.ty {
        ClusterResourceType::Node => Some(PveNodeResource {
            cgroup_mode: resource.cgroup_mode.unwrap_or_default(),
            cpu: resource.cpu.unwrap_or_default(),
            maxcpu: resource.maxcpu.unwrap_or_default(),
            id: format!(
                "remote/{remote}/node/{}",
                &resource.node.clone().unwrap_or_default()
            ),
            mem: resource.mem.unwrap_or_default(),
            maxmem: resource.maxmem.unwrap_or_default() as u64,
            node: resource.node.unwrap_or_default(),
            uptime: resource.uptime.unwrap_or_default() as u64,
            status: resource.status.unwrap_or_default(),
            level: resource.level.unwrap_or_default(),
            ha_state: resource.hastate.and_then(|state| state.parse().ok()),
        }),
        _ => None,
    }
}

pub(super) fn map_pve_lxc(remote: &str, resource: ClusterResource) -> Option<PveLxcResource> {
    match resource.ty {
        ClusterResourceType::Lxc => Some(PveLxcResource {
            cpu: resource.cpu.unwrap_or_default(),
            maxcpu: resource.maxcpu.unwrap_or_default(),
            disk: resource.disk.unwrap_or_default(),
            maxdisk: resource.maxdisk.unwrap_or_default(),
            ha_state: resource.hastate,
            id: format!(
                "remote/{remote}/guest/{}",
                &resource.vmid.unwrap_or_default()
            ),
            lock: resource.lock,
            mem: resource.mem.unwrap_or_default(),
            maxmem: resource.maxmem.unwrap_or_default() as u64,
            name: resource.name.unwrap_or_default(),
            node: resource.node.unwrap_or_default(),
            pool: resource.pool.unwrap_or_default(),
            status: resource.status.unwrap_or_default(),
            tags: resource
                .tags
                .as_deref()
                .map(pdm_api_types::pve::split_pve_tags)
                .unwrap_or_default(),
            template: resource.template.unwrap_or_default(),
            uptime: resource.uptime.unwrap_or_default() as u64,
            vmid: resource.vmid.unwrap_or_default(),
        }),
        _ => None,
    }
}

pub(super) fn map_pve_qemu(remote: &str, resource: ClusterResource) -> Option<PveQemuResource> {
    match resource.ty {
        ClusterResourceType::Qemu => Some(PveQemuResource {
            cpu: resource.cpu.unwrap_or_default(),
            maxcpu: resource.maxcpu.unwrap_or_default(),
            disk: resource.disk.unwrap_or_default(),
            maxdisk: resource.maxdisk.unwrap_or_default(),
            ha_state: resource.hastate,
            id: format!(
                "remote/{remote}/guest/{}",
                &resource.vmid.unwrap_or_default()
            ),
            lock: resource.lock,
            mem: resource.mem.unwrap_or_default(),
            maxmem: resource.maxmem.unwrap_or_default() as u64,
            name: resource.name.unwrap_or_default(),
            node: resource.node.unwrap_or_default(),
            pool: resource.pool.unwrap_or_default(),
            status: resource.status.unwrap_or_default(),
            tags: resource
                .tags
                .as_deref()
                .map(pdm_api_types::pve::split_pve_tags)
                .unwrap_or_default(),
            template: resource.template.unwrap_or_default(),
            uptime: resource.uptime.unwrap_or_default() as u64,
            vmid: resource.vmid.unwrap_or_default(),
        }),
        _ => None,
    }
}

pub(super) fn map_pve_storage(
    remote: &str,
    resource: ClusterResource,
) -> Option<PveStorageResource> {
    match resource.ty {
        ClusterResourceType::Storage => Some(PveStorageResource {
            disk: resource.disk.unwrap_or_default(),
            maxdisk: resource.maxdisk.unwrap_or_default(),
            id: format!("remote/{remote}/{}", &resource.id),
            storage: resource.storage.unwrap_or_default(),
            node: resource.node.unwrap_or_default(),
            status: resource.status.unwrap_or_default(),
            shared: resource.shared.unwrap_or_default(),
        }),
        _ => None,
    }
}

pub(super) fn map_pve_sdn(remote: &str, resource: ClusterResource) -> Option<PveNetworkResource> {
    match resource.ty {
        ClusterResourceType::Sdn => {
            let node = resource.node.unwrap_or_default();

            Some(PveNetworkResource::Zone(NetworkZoneResource {
                id: format!("remote/{remote}/sdn/{}", &resource.id),
                network: resource.sdn.unwrap_or_default(),
                node,
                // is empty in this format
                zone_type: resource.zone_type.unwrap_or_default(),
                status: SdnStatus::from_str(resource.status.unwrap_or_default().as_str())
                    .unwrap_or_default(),
                legacy: true,
            }))
        }
        _ => None,
    }
}

pub(super) fn map_pve_network(
    remote: &str,
    resource: ClusterResource,
) -> Option<PveNetworkResource> {
    match resource.ty {
        ClusterResourceType::Network => {
            let network_type = resource.network_type?;

            let id = format!("remote/{remote}/{}", &resource.id);
            let node = resource.node.unwrap_or_default();
            let network = resource.network.unwrap_or_default();
            let status = SdnStatus::from_str(resource.status.unwrap_or_default().as_str())
                .unwrap_or_default();

            match network_type {
                ClusterResourceNetworkType::Fabric => {
                    Some(PveNetworkResource::Fabric(NetworkFabricResource {
                        id,
                        network,
                        node,
                        status,
                        protocol: resource.protocol.unwrap_or_default(),
                    }))
                }
                ClusterResourceNetworkType::Zone => {
                    Some(PveNetworkResource::Zone(NetworkZoneResource {
                        id,
                        network,
                        node,
                        status,
                        zone_type: resource.zone_type.unwrap_or_default(),
                        legacy: false,
                    }))
                }
                ClusterResourceNetworkType::UnknownEnumValue(variant) => {
                    log::debug!("ignoring unknown network type variant {variant}");
                    None
                }
            }
        }
        _ => None,
    }
}

fn map_pve_resource(remote: &str, resource: ClusterResource) -> Option<Resource> {
    match resource.ty {
        ClusterResourceType::Node => map_pve_node(remote, resource).map(Resource::PveNode),
        ClusterResourceType::Lxc => map_pve_lxc(remote, resource).map(Resource::PveLxc),
        ClusterResourceType::Qemu => map_pve_qemu(remote, resource).map(Resource::PveQemu),
        ClusterResourceType::Storage => map_pve_storage(remote, resource).map(Resource::PveStorage),
        ClusterResourceType::Sdn => map_pve_sdn(remote, resource).map(Resource::PveNetwork),
        ClusterResourceType::Network => map_pve_network(remote, resource).map(Resource::PveNetwork),
        _ => None,
    }
}

fn map_pbs_node_status(remote: &str, status: NodeStatus) -> Resource {
    Resource::PbsNode(PbsNodeResource {
        cpu: status.cpu,
        maxcpu: status.cpuinfo.cpus as f64,
        // TODO: Right now there is no API to get the actual node name, as it seems
        id: format!("remote/{remote}/node/localhost"),
        name: "localhost".into(),
        mem: status.memory.used,
        maxmem: status.memory.total,
        uptime: status.uptime,
    })
}

fn map_pbs_datastore_status(
    remote: &str,
    status: DataStoreStatusListItem,
    datastore_map: &HashMap<String, pbs_api_types::DataStoreConfig>,
) -> Resource {
    let maxdisk = status.total.unwrap_or_default();
    let disk = status.used.unwrap_or_default();

    let usage = if maxdisk > 0 {
        disk as f64 / maxdisk as f64
    } else {
        0.0
    };

    let mut datastore = PbsDatastoreResource {
        id: format!("remote/{remote}/datastore/{}", status.store),
        name: status.store,
        maxdisk,
        disk,
        usage,
        avail: status.avail,
        mount_status: match status.mount_status {
            DataStoreMountStatus::NonRemovable => None,
            mount_status => Some(mount_status),
        },
        estimated_full_date: status.estimated_full_date,
        gc_summary: status.gc_status.map(Into::into),
        error: status.error,
        ..Default::default()
    };

    if let Some(store_config) = datastore_map.get(&datastore.name) {
        if let Some(store_backend) = &store_config.backend {
            match store_backend.parse::<DatastoreBackendConfig>() {
                Ok(backend_config) => {
                    if let Some(DatastoreBackendType::S3) = backend_config.ty {
                        datastore.backend_type = Some(DatastoreBackendType::S3.to_string())
                    }
                }
                Err(_) => datastore.backend_type = Some("unknown".to_string()),
            }
        }
        datastore.maintenance = store_config.maintenance_mode.clone();
        datastore.backing_device = store_config.backing_device.clone();
    }

    Resource::PbsDatastore(datastore)
}

#[api(
    // FIXME:: see list-like API calls in resource routers, we probably want more fine-grained
    // checks..
    access: {
        permission: &Permission::Anybody,
    },
    input: {
        properties: {
            "max-age": {
                description: "Maximum age (in seconds) of cached remote resources. If remote is not \
reachable or returns an error for the location, the last value from the cache will be returned in \
any case",
                default: 24*60*60,
                optional: true,
            },
            view: {
                schema: VIEW_ID_SCHEMA,
                optional: true,
            },
        }
    },
    returns: {
        description: "Map of remote name to its cached location information.",
        type: Object,
        properties: {},
        additional_properties: true,
    },
)]
/// Get the location info of the selected view (or all remotes)
async fn get_location_info(
    max_age: u64,
    view: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<HashMap<String, CachedLocationInfo>, Error> {
    let remotes = RemoteIterator::new(pdm_config::remotes::instance())?;

    let mut futures = Vec::new();

    let auth_id = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let allow_all = check_all_remotes_allowed(&user_info, &auth_id, view.as_deref())?;

    let view = views::get_optional_view(view.as_deref())?;

    for (remote_name, remote) in remotes {
        if let Some(view) = &view {
            if view.can_skip_remote(&remote_name) {
                continue;
            }
        } else if !allow_all && !check_remote_priv(&user_info, &auth_id, &remote_name) {
            continue;
        }

        let view = view.clone();
        let future = async move {
            match crate::location_cache::get_location_info_for_remote(&remote, max_age).await {
                Ok(Some(info)) => match &view {
                    Some(view) => {
                        // any age will do to tell where the resources are
                        let resources = match get_cached_resources(&remote_name, i64::MAX as u64)
                            .await
                            .ok()
                            .flatten()
                        {
                            Some(cached) => cached.resources,
                            None => get_resources_for_remote(&remote, i64::MAX as u64)
                                .await
                                .unwrap_or_default(),
                        };
                        filter_location_info(view, &remote_name, info, &resources)
                            .map(|info| (remote_name, info))
                    }
                    None => Some((remote_name, info)),
                },
                Ok(None) => None,
                Err(err) => {
                    log::debug!("error on getting location data from cache: {err}");
                    None
                }
            }
        };

        futures.push(future);
    }

    let res = join_all(futures).await;
    Ok(res.into_iter().flatten().collect())
}

/// Keeps the nodes that a view includes or that hold a resource it includes, so that a view of
/// guests shows where they run. Resources of Proxmox Backup Server have no node, so one of them
/// keeps the locations of its remote.
fn filter_location_info(
    view: &views::View,
    remote: &str,
    mut info: CachedLocationInfo,
    resources: &[Resource],
) -> Option<CachedLocationInfo> {
    let mut nodes = HashSet::new();
    let mut without_node = false;
    for resource in resources
        .iter()
        .filter(|r| view.resource_matches(remote, r))
    {
        match resource.as_resource_view().node() {
            Some(node) => {
                nodes.insert(node);
            }
            None => without_node = true,
        }
    }
    info.node_locations.retain(|node, _| {
        without_node || nodes.contains(node.as_str()) || view.is_node_included(remote, node)
    });
    (!info.node_locations.is_empty()).then_some(info)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use crate::api::resources::{
        RemoteWithResources, is_remotes_only, map_node_subscription_list_to_state,
        map_pbs_datastore_status, map_pve_lxc, map_pve_qemu, resource_matches_search_term,
        take_view_from_search,
    };
    use crate::views::View;
    use pdm_api_types::Authid;
    use pdm_api_types::remotes::{Remote, RemoteType};
    use pdm_api_types::resource::{PbsDatastoreStatus, PveStorageResource, Resource};
    use pdm_api_types::subscription::{
        NodeSubscriptionInfo, RemoteSubscriptionState, SubscriptionLevel,
    };
    use pdm_api_types::views::ViewConfigEntry;
    use pdm_search::{Search, SearchTerm};
    use proxmox_section_config::typed::ApiSectionDataEntry;
    use proxmox_subscription::SubscriptionStatus;

    #[test]
    fn subscription_state() {
        use RemoteSubscriptionState as State;
        use SubscriptionLevel as Level;

        let active = |level| {
            Some(NodeSubscriptionInfo {
                status: SubscriptionStatus::Active,
                level,
                ..Default::default()
            })
        };
        let expired = Some(NodeSubscriptionInfo {
            status: SubscriptionStatus::Expired,
            level: Level::Premium,
            ..Default::default()
        });

        let cases = [
            (
                vec![active(Level::Premium), active(Level::Premium)],
                State::Active,
            ),
            (
                vec![active(Level::Community), active(Level::Premium)],
                State::Mixed,
            ),
            (vec![active(Level::Premium), expired.clone()], State::None),
            (
                vec![active(Level::Premium), active(Level::None)],
                State::None,
            ),
            (vec![None, active(Level::Premium)], State::Active),
            (
                vec![None, active(Level::Community), active(Level::Premium)],
                State::Mixed,
            ),
            (vec![None, active(Level::Premium), expired], State::None),
            (
                vec![active(Level::Unknown), active(Level::Basic)],
                State::Active,
            ),
            (vec![None, active(Level::Unknown)], State::Unknown),
        ];

        for (count, (infos, expected)) in cases.into_iter().enumerate() {
            let infos: HashMap<String, Option<NodeSubscriptionInfo>> = infos
                .into_iter()
                .enumerate()
                .map(|(i, info)| (format!("node{i}"), info))
                .collect();
            assert!(
                map_node_subscription_list_to_state(&infos) == expected,
                "case: {count}"
            );
        }
    }

    #[test]
    fn guest_lock_and_ha_state() {
        let cluster_resource = |ty: &str, lock: Option<&str>, hastate: Option<&str>| {
            serde_json::from_value(json!({
                "id": format!("{ty}/100"),
                "type": ty,
                "vmid": 100,
                "lock": lock,
                "hastate": hastate,
            }))
            .unwrap()
        };

        let qemu = cluster_resource("qemu", Some("backup"), Some("started"));
        let qemu = map_pve_qemu("remote", qemu).unwrap();
        assert_eq!(qemu.lock.as_deref(), Some("backup"));
        assert_eq!(qemu.ha_state.as_deref(), Some("started"));

        let lxc = map_pve_lxc("remote", cluster_resource("lxc", None, None)).unwrap();
        assert_eq!((lxc.lock, lxc.ha_state), (None, None));

        // resources cached by an older version lack both fields
        let cached: Resource = serde_json::from_value(json!({
            "type": "pve-lxc",
            "cpu": 0.0,
            "maxcpu": 1.0,
            "disk": 0,
            "maxdisk": 0,
            "id": "remote/remote/guest/100",
            "maxmem": 0,
            "mem": 0,
            "name": "ct",
            "node": "node",
            "pool": "",
            "status": "stopped",
            "template": false,
            "uptime": 0,
            "vmid": 100,
        }))
        .unwrap();
        let Resource::PveLxc(cached) = cached else {
            panic!("not a container: {cached:?}");
        };
        assert_eq!((cached.lock, cached.ha_state), (None, None));
    }

    #[test]
    fn pbs_datastore_health() {
        let config: HashMap<_, _> = [json!({
            "name": "usb",
            "path": "/mnt/datastore/usb",
            "backing-device": "8f1b0c4e-5f3a-4b9e-9a51-6d2c1e0f7a42",
        })]
        .into_iter()
        .map(|config| {
            let config: pbs_api_types::DataStoreConfig = serde_json::from_value(config).unwrap();
            (config.name.clone(), config)
        })
        .collect();
        let map = |status| {
            let status = serde_json::from_value(status).unwrap();
            match map_pbs_datastore_status("remote", status, &config) {
                Resource::PbsDatastore(datastore) => datastore,
                other => panic!("not a datastore: {other:?}"),
            }
        };

        // older Proxmox Backup Server versions send neither the mount status nor the backend type
        let datastore = map(json!({
            "store": "store",
            "total": 400,
            "used": 100,
            "avail": 300,
            "estimated-full-date": 1800000000,
            "gc-status": {
                "upid": "UPID:pbs:00000A6E:00002B7A:00000002:6900B2C0:garbage_collection:store:root@pam:",
                "index-file-count": 2,
                "index-data-bytes": 3000,
                "disk-bytes": 100,
                "disk-chunks": 1,
                "removed-bytes": 50,
                "removed-chunks": 1,
                "pending-bytes": 20,
                "pending-chunks": 1,
                "removed-bad": 0,
                "still-bad": 1,
            },
        }));
        assert_eq!(datastore.usage, 0.25);
        assert_eq!(datastore.avail, Some(300));
        assert_eq!(datastore.mount_status, None);
        assert_eq!(datastore.estimated_full_date, Some(1800000000));
        let gc_summary = datastore.gc_summary.as_ref().unwrap();
        assert_eq!(gc_summary.last_run, Some(0x6900B2C0));
        assert_eq!(gc_summary.deduplication_factor, 30.0);
        assert_eq!(gc_summary.bad_chunks, 1);
        assert_eq!(datastore.status(), PbsDatastoreStatus::Online);

        // full for the Proxmox Backup Server although blocks are reserved, no garbage collection
        // completed yet
        let datastore = map(json!({
            "store": "ext4",
            "total": 100,
            "used": 95,
            "avail": 0,
            "estimated-full-date": 0,
            "gc-status": {
                "index-file-count": 0,
                "index-data-bytes": 0,
                "disk-bytes": 0,
                "disk-chunks": 0,
                "removed-bytes": 0,
                "removed-chunks": 0,
                "pending-bytes": 0,
                "pending-chunks": 0,
                "removed-bad": 0,
                "still-bad": 0,
            },
        }));
        assert_eq!((datastore.disk, datastore.maxdisk), (95, 100));
        assert_eq!(datastore.avail, Some(0));
        let gc_summary = datastore.gc_summary.as_ref().unwrap();
        assert_eq!(gc_summary.last_run, None);
        assert_eq!(gc_summary.deduplication_factor, 1.0);

        let datastore = map(json!({
            "store": "usb",
            "mount-status": "notmounted",
            "backend-type": "filesystem",
        }));
        assert!(datastore.backing_device.is_some());
        assert_eq!((datastore.avail, &datastore.gc_summary), (None, &None));
        assert_eq!(datastore.status(), PbsDatastoreStatus::NotMounted);

        let datastore = map(json!({
            "store": "broken",
            "mount-status": "nonremovable",
            "error": "unable to open chunk store",
        }));
        assert_eq!(datastore.mount_status, None);
        assert_eq!(
            datastore.error.as_deref(),
            Some("unable to open chunk store")
        );
        assert_eq!(datastore.status(), PbsDatastoreStatus::Error);

        // resources cached by an older version lack the health information
        let cached: Resource = serde_json::from_value(json!({
            "type": "pbs-datastore",
            "id": "remote/remote/datastore/store",
            "name": "store",
            "disk": 100,
            "maxdisk": 400,
            "usage": 0.25,
            "maintenance": "read-only",
        }))
        .unwrap();
        let Resource::PbsDatastore(cached) = cached else {
            panic!("not a datastore: {cached:?}");
        };
        assert_eq!((cached.avail, &cached.gc_summary), (None, &None));
        assert_eq!(cached.status(), PbsDatastoreStatus::UnderMaintenance);
    }

    #[test]
    fn remote_type_term() {
        let resource = Resource::PveStorage(PveStorageResource {
            disk: 0,
            maxdisk: 0,
            id: "remote/remote/storage/node/local".into(),
            storage: "local".into(),
            node: "node".into(),
            status: "available".into(),
            shared: false,
        });
        let matches = |remote_type, search: &str| {
            Search::from(search).matches(|term| {
                resource_matches_search_term("remote", remote_type, &resource, term)
            })
        };

        assert!(matches(RemoteType::Pve, "remote-type:pve"));
        assert!(matches(RemoteType::Pve, "Remote-Type:PVE"));
        assert!(!matches(RemoteType::Pve, "remote-type:pbs"));
        assert!(!matches(RemoteType::Pve, "remote-type:pbs foo"));
        assert!(matches(RemoteType::Pve, "remote-type:pbs local"));
        assert!(matches(RemoteType::Pbs, "remote-type:pbs foo"));
    }

    #[test]
    fn view_from_search() {
        let take_view = |view, search: &str| {
            let mut search = Search::from(search);
            take_view_from_search(view, &mut search).map(|view| (view, search.to_string()))
        };

        let cases = [
            (None, "foo", None, "foo"),
            (Some("a"), "foo", Some("a"), "foo"),
            (None, "+view:a foo", Some("a"), "foo"),
            (None, "view:a", Some("a"), ""),
            (None, "View:a", Some("a"), ""),
            (Some("a"), "view:a +view:a", Some("a"), ""),
        ];
        for (view, search, expected_view, expected_search) in cases {
            let (selected, rest) = take_view(view, search).unwrap();
            assert_eq!(selected.as_deref(), expected_view, "search: {search}");
            assert_eq!(rest, expected_search, "search: {search}");
        }

        assert!(take_view(Some("a"), "view:b").is_err());
        assert!(take_view(None, "+view:a view:b").is_err());
    }

    #[test]
    fn is_remote_only() {
        let remote_term = SearchTerm::new("foo").category(Some("remote"));
        let remote_term_optional = remote_term.clone().optional(true);

        let other_term = SearchTerm::new("foo");
        let other_term_optional = other_term.clone().optional(true);

        let type_remote_term = SearchTerm::new("remote").category(Some("type"));
        let type_remote_term_optional = type_remote_term.clone().optional(true);

        let type_other_term = SearchTerm::new("foo").category(Some("type"));
        let type_other_term_optional = type_other_term.clone().optional(true);

        let cases = vec![
            (vec![other_term.clone()], false),
            (vec![other_term_optional.clone()], false),
            (vec![remote_term.clone()], false),
            (vec![remote_term_optional.clone()], false),
            (vec![type_other_term.clone()], false),
            (vec![type_other_term_optional.clone()], false),
            (
                vec![SearchTerm::new("re").optional(true).category(Some("type"))],
                true,
            ),
            (vec![type_remote_term.clone()], true),
            (vec![type_remote_term_optional.clone()], true),
            (
                vec![
                    type_remote_term_optional.clone(),
                    other_term_optional.clone(),
                ],
                false,
            ),
            (
                vec![
                    type_other_term_optional.clone(),
                    other_term_optional.clone(),
                ],
                false,
            ),
            (
                vec![
                    type_remote_term.clone(),
                    type_other_term_optional.clone(),
                    other_term_optional.clone(),
                ],
                true,
            ),
            (vec![other_term.clone(), type_remote_term.clone()], true),
        ];

        for (count, (case, expected)) in cases.into_iter().enumerate() {
            let search = Search::from_iter(case.into_iter());
            assert_eq!(is_remotes_only(&search), expected, "case: {count}");
        }
    }

    #[test]
    fn filter_resources_in_view() {
        let config = ViewConfigEntry::parse_section_config(
            "views.cfg",
            "
view: test
    include remote=failed
    include resource-id=remote/a/storage/node/local
",
        )
        .unwrap();
        let ViewConfigEntry::View(config) = config.get("test").unwrap();
        let view = View::new(config.clone());

        let make_remote = |name: &str, failed: bool| {
            let storages: &[&str] = if failed { &[] } else { &["local", "other"] };
            RemoteWithResources {
                remote_name: name.into(),
                remote: Remote {
                    ty: RemoteType::Pve,
                    id: name.into(),
                    nodes: Vec::new(),
                    authid: Authid::root_auth_id().clone(),
                    token: String::new(),
                    web_url: None,
                    disable: None,
                },
                resources: storages
                    .iter()
                    .map(|storage| {
                        Resource::PveStorage(PveStorageResource {
                            disk: 0,
                            maxdisk: 0,
                            id: format!("remote/{name}/storage/node/{storage}"),
                            storage: storage.to_string(),
                            node: "node".into(),
                            status: "available".into(),
                            shared: false,
                        })
                    })
                    .collect(),
                error: failed.then(|| "error".into()),
            }
        };

        let cases = [
            ("a", false, "+type:remote", Some(vec![])),
            ("b", false, "+type:remote", None),
            ("failed", true, "+type:remote", Some(vec![])),
            ("c", true, "+type:remote", None),
            ("a", false, "", Some(vec!["local"])),
            ("a", false, "other", Some(vec![])),
            ("b", false, "", None),
        ];
        for (name, failed, search, expected) in cases {
            let mut remote = make_remote(name, failed);
            let search = Search::from(search);
            let remotes_only = is_remotes_only(&search);

            let in_view = remote.filter_resources(Some(&view), None, &search, remotes_only);
            let names: Vec<&str> = remote.resources.iter().map(Resource::name).collect();
            assert_eq!(
                in_view.then_some(names),
                expected,
                "remote: {name}, search: {search}"
            );
        }
    }

    #[test]
    fn filter_cached_locations_by_view() {
        use pdm_api_types::{CachedLocationInfo, Location};

        let config = ViewConfigEntry::parse_section_config(
            "views.cfg",
            "
view: test
    include resource-id=remote/a/node/n1
",
        )
        .unwrap();
        let ViewConfigEntry::View(config) = config.get("test").unwrap();
        let view = View::new(config.clone());

        let loc = |latitude| Location {
            name: None,
            latitude,
            longitude: 16.0,
        };
        let info = CachedLocationInfo {
            node_locations: HashMap::from([
                ("n1".to_string(), loc(48.0)),
                ("n2".to_string(), loc(49.0)),
            ]),
        };

        let filtered = super::filter_location_info(&view, "a", info.clone(), &[]).unwrap();
        assert_eq!(filtered.node_locations.len(), 1);
        assert!(filtered.node_locations.contains_key("n1"));
        assert!(!filtered.node_locations.contains_key("n2"));

        assert!(super::filter_location_info(&view, "other", info.clone(), &[]).is_none());

        // a view without nodes keeps the nodes its resources are on
        let config = ViewConfigEntry::parse_section_config(
            "views.cfg",
            "
view: storages
    include exact:resource-type=storage
",
        )
        .unwrap();
        let ViewConfigEntry::View(config) = config.get("storages").unwrap();
        let view = View::new(config.clone());
        let resources = [Resource::PveStorage(PveStorageResource {
            disk: 1,
            maxdisk: 2,
            id: "remote/a/storage/n2/local".into(),
            storage: "local".into(),
            node: "n2".into(),
            status: "available".into(),
            shared: false,
        })];

        let filtered = super::filter_location_info(&view, "a", info.clone(), &resources).unwrap();
        assert_eq!(filtered.node_locations.len(), 1);
        assert!(filtered.node_locations.contains_key("n2"));

        assert!(super::filter_location_info(&view, "a", info, &[]).is_none());
    }

    #[tokio::test]
    async fn resources_refresh_is_shared_and_remembers_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::{failed_resources_refresh, refresh_resources};

        static FETCHES: AtomicUsize = AtomicUsize::new(0);
        let remote = Remote {
            ty: RemoteType::Pve,
            id: "refresh-test".to_string(),
            nodes: Vec::new(),
            authid: "root@pam".parse().unwrap(),
            token: String::new(),
            web_url: None,
            disable: None,
        };
        let (gate, wait) = tokio::sync::oneshot::channel::<()>();

        // a second request while the refresh runs waits for the same one
        let first = refresh_resources(&remote, move || async move {
            FETCHES.fetch_add(1, Ordering::SeqCst);
            let _ = wait.await;
            Err::<Vec<Resource>, _>(anyhow::format_err!("no answer"))
        });
        let second = refresh_resources(&remote, || async {
            FETCHES.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        });
        assert!(failed_resources_refresh(&remote).is_none());
        gate.send(()).unwrap();
        assert!(first.await.is_err());
        assert!(second.await.is_err());
        assert_eq!(FETCHES.load(Ordering::SeqCst), 1);
        assert!(failed_resources_refresh(&remote).is_some());

        // neither the failure nor a running refresh answer for an edited remote
        let mut edited = remote.clone();
        edited.authid = "admin@pdm".parse().unwrap();
        assert!(failed_resources_refresh(&edited).is_none());
        let (gate, wait) = tokio::sync::oneshot::channel::<()>();
        let old = refresh_resources(&remote, move || async move {
            let _ = wait.await;
            Ok(Vec::new())
        });
        let new = refresh_resources(&edited, || async {
            Err::<Vec<Resource>, _>(anyhow::format_err!("edited"))
        });
        assert!(new.await.is_err());
        gate.send(()).unwrap();
        assert!(old.await.is_ok());
        assert!(failed_resources_refresh(&edited).is_some());

        // a successful refresh clears the failure
        assert!(
            refresh_resources(&edited, || async { Ok(Vec::new()) })
                .await
                .is_ok()
        );
        assert!(failed_resources_refresh(&edited).is_none());
    }
}
