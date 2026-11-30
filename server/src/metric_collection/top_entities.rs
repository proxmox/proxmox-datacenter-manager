use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use pdm_api_types::resource::{
    GuestIoRanking, PveLxcResource, PveQemuResource, Resource, ResourceRrdData, TopEntities,
    TopEntity,
};
use pdm_api_types::views::LeaderboardType;

use super::rrd_cache;

/// Compare the rank of two entries by their value. For the same value, the entry that comes first
/// by remote and resource ID ranks higher, so that the result does not depend on the order in which
/// remotes and resources are read.
fn rank_order(a: (f64, &str, &Resource), b: (f64, &str, &Resource)) -> Ordering {
    a.0.total_cmp(&b.0)
        .then_with(|| b.1.cmp(a.1))
        .then_with(|| b.2.global_id().cmp(a.2.global_id()))
}

/// Insert an entry into a list sorted by ascending rank, keeping only the `limit` highest ones.
fn insert_sorted(list: &mut Vec<(f64, TopEntity)>, value: (f64, TopEntity), limit: usize) {
    fn rank((value, entity): &(f64, TopEntity)) -> (f64, &str, &Resource) {
        (*value, &entity.remote, &entity.resource)
    }
    let index = list.partition_point(|entry| rank_order(rank(entry), rank(&value)).is_lt());
    list.insert(index, value);
    if list.len() > limit {
        list.remove(0);
    }
}

// for now simple sum of the values => area under the graph curve
fn calculate_coefficient(values: &proxmox_rrd::Entry) -> f64 {
    let mut coefficient = 0.0;
    for point in values.data.iter() {
        let value = point.unwrap_or_default();
        if value.is_finite() {
            coefficient += value;
        }
    }

    coefficient
}

/// Calculate the top `num` entities of the given lists.
// FIXME: cache the values instead of calculate freshly every time?
// FIXME: find better way to enumerate nodes/guests/etc.(instead of relying on the cache)
pub fn calculate_top(
    remotes: &HashMap<String, pdm_api_types::remotes::Remote>,
    timeframe: proxmox_rrd_api_types::RrdTimeframe,
    num: usize,
    lists: &[LeaderboardType],
    check_remote_privs: impl Fn(&str) -> bool,
    is_resource_included: impl Fn(&str, &Resource) -> bool,
) -> TopEntities {
    // every list reads the metrics of each of its resources, so skip those not shown
    let wanted = |list| lists.contains(&list);

    let mut guest_cpu = Vec::new();
    let mut guest_memory = Vec::new();
    let mut node_cpu = Vec::new();
    let mut node_memory = Vec::new();
    let mut storage_usage = Vec::new();

    let mut io_lists: Vec<_> = [
        (LeaderboardType::GuestNetIn, "net_in"),
        (LeaderboardType::GuestNetOut, "net_out"),
        (LeaderboardType::GuestDiskRead, "disk_read"),
        (LeaderboardType::GuestDiskWrite, "disk_write"),
    ]
    .into_iter()
    .filter(|(ty, _)| wanted(*ty))
    .map(|(ty, metric)| (ty, metric, Vec::new(), 0))
    .collect();
    let interval = (!io_lists.is_empty()).then(super::remote_collection_task::collection_interval);
    let now = proxmox_time::epoch_i64() as u64;

    for (remote_name, remote) in remotes {
        if remote.is_disabled() || !check_remote_privs(remote_name) {
            continue;
        }

        if let Ok(Some(data)) =
            crate::api::resources::get_cached_resources_blocking(remote_name, i64::MAX as u64)
        {
            let mut seen_shared_storages = HashSet::new();
            for res in data.resources {
                if !is_resource_included(remote_name, &res) {
                    continue;
                }

                let id = res.id().to_string();
                let name = format!("pve/{remote_name}/{id}");
                match &res {
                    Resource::PveStorage(_) | Resource::PbsDatastore(_)
                        if wanted(LeaderboardType::StorageUsage) =>
                    {
                        let rrd_name = match &res {
                            Resource::PveStorage(storage)
                                if storage.status == "available"
                                    && !(storage.shared
                                        && seen_shared_storages.contains(&storage.storage)) =>
                            {
                                &name
                            }
                            Resource::PbsDatastore(store) => {
                                &format!("pbs/{remote_name}/datastore/{}", store.name)
                            }
                            _ => continue,
                        };
                        if let Some((usage, rrd_data)) =
                            get_usage(timeframe, rrd_name, "disk_used", "disk_total")
                        {
                            if let Resource::PveStorage(storage) = &res {
                                if storage.shared {
                                    seen_shared_storages.insert(storage.storage.clone());
                                }
                            }
                            let entity = top_entity(remote_name, &res, rrd_data);
                            insert_sorted(&mut storage_usage, (usage, entity), num);
                        }
                    }
                    Resource::PveStorage(_) | Resource::PbsDatastore(_) => {}
                    Resource::PveQemu(PveQemuResource { template, .. })
                    | Resource::PveLxc(PveLxcResource { template, .. }) => {
                        if !*template && res.status() == "running" {
                            for (_, metric, entries, unavailable) in &mut io_lists {
                                let sample = rrd_cache::get_cache()
                                    .extract_data(
                                        &name,
                                        metric,
                                        proxmox_rrd_api_types::RrdTimeframe::Day,
                                        proxmox_rrd_api_types::RrdMode::Average,
                                    )
                                    .ok()
                                    .flatten()
                                    .and_then(|data| complete_rate(data, now, interval.unwrap()));
                                if let Some((rate, series)) = sample {
                                    insert_sorted(
                                        entries,
                                        (rate, top_entity(remote_name, &res, series)),
                                        num,
                                    );
                                } else {
                                    *unavailable += 1;
                                }
                            }
                        }
                        if wanted(LeaderboardType::GuestCpu) {
                            if let Some(entity) =
                                get_entity(timeframe, remote_name, &res, &name, "cpu_current")
                            {
                                insert_sorted(&mut guest_cpu, entity, num);
                            }
                        }
                        if wanted(LeaderboardType::GuestMemory) {
                            if let Some((usage, rrd_data)) =
                                get_usage(timeframe, &name, "mem_used", "mem_total")
                            {
                                let entity = top_entity(remote_name, &res, rrd_data);
                                insert_sorted(&mut guest_memory, (usage, entity), num);
                            }
                        }
                    }
                    Resource::PveNode(_) | Resource::PbsNode(_) => {
                        // pbs node datapoints are always saved with 'host' instead of nodename
                        let name = if remote.ty == pdm_api_types::remotes::RemoteType::Pbs {
                            format!("pbs/{remote_name}/host")
                        } else {
                            name
                        };
                        if wanted(LeaderboardType::NodeCpu) {
                            if let Some(entity) =
                                get_entity(timeframe, remote_name, &res, &name, "cpu_current")
                            {
                                insert_sorted(&mut node_cpu, entity, num);
                            }
                        }
                        if wanted(LeaderboardType::NodeMemory) {
                            if let Some((usage, rrd_data)) =
                                get_usage(timeframe, &name, "mem_used", "mem_total")
                            {
                                let entity = top_entity(remote_name, &res, rrd_data);
                                insert_sorted(&mut node_memory, (usage, entity), num);
                            }
                        }
                    }
                    Resource::PveNetwork(_) => {}
                }
            }
        }
    }

    let collect_entities = |list: Vec<(f64, TopEntity)>| -> Vec<TopEntity> {
        list.into_iter().map(|(_, entity)| entity).collect()
    };

    TopEntities {
        guest_io: io_lists
            .into_iter()
            .map(|(ranking, _, entries, unavailable)| GuestIoRanking {
                ranking,
                entries: collect_entities(entries),
                unavailable,
            })
            .collect(),
        guest_cpu: collect_entities(guest_cpu),
        guest_memory: collect_entities(guest_memory),
        node_cpu: collect_entities(node_cpu),
        node_memory: collect_entities(node_memory),
        storage_usage: collect_entities(storage_usage),
    }
}

/// Exclude open buckets. Collection can lag behind the current bucket by a polling interval.
fn complete_rate(
    mut series: proxmox_rrd::Entry,
    now: u64,
    interval: u64,
) -> Option<(f64, ResourceRrdData)> {
    let complete = now
        .checked_sub(series.start)?
        .checked_div(series.resolution)? as usize;
    series.data.truncate(complete);
    for sample in &mut series.data {
        *sample = sample.filter(|rate| rate.is_finite() && *rate >= 0.0);
    }
    let (idx, rate) = series
        .data
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, value)| Some((i, (*value)?)))?;
    let end = series.start + (idx as u64 + 1) * series.resolution;
    // The next poll may still be fetching samples when the interval elapses.
    let max_age = interval.saturating_add(series.resolution.saturating_mul(2));
    (now - end <= max_age).then_some((
        rate,
        ResourceRrdData {
            start: series.start,
            resolution: series.resolution,
            data: series.data,
        },
    ))
}

fn top_entity(remote_name: &str, res: &Resource, rrd_data: ResourceRrdData) -> TopEntity {
    TopEntity {
        remote: remote_name.to_string(),
        resource: res.clone(),
        rrd_data,
    }
}

/// Read a metric over the timeframe, with the sum of its values. `None` if that sum is not
/// positive.
fn get_metric(
    timeframe: proxmox_rrd_api_types::RrdTimeframe,
    name: &str,
    metric: &str,
) -> Option<(f64, ResourceRrdData)> {
    let cache = rrd_cache::get_cache();

    let values = cache
        .extract_data(
            name,
            metric,
            timeframe,
            proxmox_rrd_api_types::RrdMode::Average,
        )
        .ok()??;
    let coefficient = calculate_coefficient(&values);
    (coefficient > 0.0).then(|| {
        let rrd_data = ResourceRrdData {
            start: values.start,
            resolution: values.resolution,
            data: values.data,
        };
        (coefficient, rrd_data)
    })
}

fn get_entity(
    timeframe: proxmox_rrd_api_types::RrdTimeframe,
    remote_name: &str,
    res: &Resource,
    name: &str,
    metric: &str,
) -> Option<(f64, TopEntity)> {
    let (coefficient, rrd_data) = get_metric(timeframe, name, metric)?;
    Some((coefficient, top_entity(remote_name, res, rrd_data)))
}

/// Get the usage as the ratio of a used and a total metric, both over the whole timeframe and for
/// each data point.
fn get_usage(
    timeframe: proxmox_rrd_api_types::RrdTimeframe,
    name: &str,
    used_metric: &str,
    total_metric: &str,
) -> Option<(f64, ResourceRrdData)> {
    let (used_sum, mut used) = get_metric(timeframe, name, used_metric)?;
    let (total_sum, total) = get_metric(timeframe, name, total_metric)?;
    used.data = usage_ratios(&used.data, &total.data)?;
    Some((used_sum / total_sum, used))
}

/// Divide each used by the total value, `None` if the series have a different length. A point
/// without a positive total has no ratio.
fn usage_ratios(used: &[Option<f64>], total: &[Option<f64>]) -> Option<Vec<Option<f64>>> {
    if used.len() != total.len() {
        return None;
    }
    let ratios = used
        .iter()
        .zip(total)
        .map(|(used, total)| match (used, total) {
            (Some(used), Some(total)) if *total > 0.0 => Some(used / total),
            _ => None,
        })
        .collect();
    Some(ratios)
}

#[cfg(test)]
mod tests {
    use pdm_api_types::resource::{PveStorageResource, Resource, TopEntity};

    use super::{insert_sorted, usage_ratios};

    fn pve_storage(remote: &str, node: &str, storage: &str, disk: u64, shared: bool) -> Resource {
        Resource::PveStorage(PveStorageResource {
            disk,
            maxdisk: 100,
            id: format!("remote/{remote}/storage/{node}/{storage}"),
            storage: storage.into(),
            node: node.into(),
            status: "available".into(),
            shared,
        })
    }

    #[test]
    fn rank_ties_by_remote_and_id() {
        let entry = |value, remote: &str, storage| {
            let resource = pve_storage(remote, "node", storage, 0, false);
            let entity = TopEntity {
                remote: remote.into(),
                resource,
                rrd_data: Default::default(),
            };
            (value, entity)
        };
        let entries = [
            entry(0.5, "b", "x"),
            entry(0.9, "a", "y"),
            entry(0.5, "a", "x"),
            entry(0.5, "a", "z"),
        ];

        // the same result in any order, the highest rank last
        for order in [[0, 1, 2, 3], [3, 2, 1, 0], [2, 0, 3, 1]] {
            let mut list = Vec::new();
            for index in order {
                insert_sorted(&mut list, entries[index].clone(), 3);
            }
            let ids: Vec<&str> = list.iter().map(|(_, e)| e.resource.global_id()).collect();
            assert_eq!(
                ids,
                [
                    "remote/a/storage/node/z",
                    "remote/a/storage/node/x",
                    "remote/a/storage/node/y",
                ]
            );
        }
    }

    #[test]
    fn latest_complete_rate() {
        let series = || proxmox_rrd::Entry::new(120, 60, vec![Some(90.0), Some(0.0), Some(30.0)]);
        assert_eq!(super::complete_rate(series(), 270, 60).unwrap().0, 0.0);
        assert_eq!(super::complete_rate(series(), 360, 60).unwrap().0, 30.0);
        assert_eq!(super::complete_rate(series(), 361, 60).unwrap().0, 30.0);
        assert_eq!(super::complete_rate(series(), 480, 60).unwrap().0, 30.0);
        assert!(super::complete_rate(series(), 481, 60).is_none());
        assert!(super::complete_rate(series(), 179, 60).is_none());
    }

    #[test]
    fn usage_ratio_series() {
        assert_eq!(
            usage_ratios(&[Some(1.0), None, Some(3.0)], &[Some(4.0), Some(4.0), None]),
            Some(vec![Some(0.25), None, None])
        );
        assert_eq!(
            usage_ratios(&[Some(0.0), Some(1.0)], &[Some(0.0), Some(0.0)]),
            Some(vec![None, None])
        );
        assert_eq!(usage_ratios(&[Some(1.0)], &[Some(4.0), Some(4.0)]), None);
    }
}
