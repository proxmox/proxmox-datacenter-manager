use std::collections::HashMap;

use pdm_api_types::resource::{Resource, ResourceRrdData, TopEntities, TopEntity};

use super::rrd_cache;

fn insert_sorted<T>(vec: &mut Vec<(usize, T)>, value: (usize, T), limit: usize) {
    let index = match vec.binary_search_by_key(&value.0, |(idx, _)| *idx) {
        Ok(idx) | Err(idx) => idx,
    };

    vec.insert(index, value);
    if vec.len() > limit {
        for _ in 0..(vec.len() - limit) {
            vec.remove(0);
        }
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

// FIXME: cache the values instead of calculate freshly every time?
// FIXME: find better way to enumerate nodes/guests/etc.(instead of relying on the cache)
pub fn calculate_top(
    remotes: &HashMap<String, pdm_api_types::remotes::Remote>,
    timeframe: proxmox_rrd_api_types::RrdTimeframe,
    num: usize,
    check_remote_privs: impl Fn(&str) -> bool,
    is_resource_included: impl Fn(&str, &Resource) -> bool,
) -> TopEntities {
    let mut guest_cpu = Vec::new();
    let mut node_cpu = Vec::new();
    let mut node_memory = Vec::new();

    for (remote_name, remote) in remotes {
        if !check_remote_privs(remote_name) {
            continue;
        }

        if let Ok(Some(data)) =
            crate::api::resources::get_cached_resources_blocking(remote_name, i64::MAX as u64)
        {
            for res in data.resources {
                if !is_resource_included(remote_name, &res) {
                    continue;
                }

                let id = res.id().to_string();
                let name = format!("pve/{remote_name}/{id}");
                match &res {
                    Resource::PveStorage(_) => {}
                    Resource::PveQemu(_) | Resource::PveLxc(_) => {
                        if let Some(entity) =
                            get_entity(timeframe, remote_name, &res, &name, "cpu_current")
                        {
                            let coefficient = (entity.0 * 100.0).round() as usize;
                            insert_sorted(&mut guest_cpu, (coefficient, entity.1), num);
                        }
                    }
                    Resource::PveNode(_) | Resource::PbsNode(_) => {
                        // pbs node datapoints are always saved with 'host' instead of nodename
                        let name = if remote.ty == pdm_api_types::remotes::RemoteType::Pbs {
                            format!("pbs/{remote_name}/host")
                        } else {
                            name
                        };
                        if let Some(entity) =
                            get_entity(timeframe, remote_name, &res, &name, "cpu_current")
                        {
                            let coefficient = (entity.0 * 100.0).round() as usize;
                            insert_sorted(&mut node_cpu, (coefficient, entity.1), num);
                        }
                        if let Some((usage, rrd_data)) =
                            get_usage(timeframe, &name, "mem_used", "mem_total")
                        {
                            let coefficient = (100.0 * usage).round() as usize;
                            let entity = top_entity(remote_name, &res, rrd_data);
                            insert_sorted(&mut node_memory, (coefficient, entity), num);
                        }
                    }
                    Resource::PveNetwork(_) => {}
                    Resource::PbsDatastore(_) => {}
                }
            }
        }
    }

    TopEntities {
        guest_cpu: guest_cpu.into_iter().map(|(_, entity)| entity).collect(),
        node_cpu: node_cpu.into_iter().map(|(_, entity)| entity).collect(),
        node_memory: node_memory.into_iter().map(|(_, entity)| entity).collect(),
    }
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
    use super::usage_ratios;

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
