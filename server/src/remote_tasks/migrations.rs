use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Error;
use futures::FutureExt;
use http::uri::Authority;

use pdm_api_types::firewall::GuestKind;
use pdm_api_types::remotes::{Remote, RemoteType};
use pdm_api_types::{NativeUpid, RemoteUpid, RunningMigration, TaskFilters, guest_task_vmid};
use pve_api_types::{PveUpid, TaskLogLine};

use crate::acl::Access;
use crate::remote_cache::RemoteMappingCache;
use crate::views;

use super::task_cache::MigrationTarget;
use super::{TaskScope, select_tasks};

pub(super) const MIGRATION_WORKERS: [(&str, GuestKind); 2] =
    [("qmigrate", GuestKind::Qemu), ("vzmigrate", GuestKind::Lxc)];

const LOG_LINES: u64 = 50;
const LOG_DEADLINE: Duration = Duration::from_secs(10);
const LOG_RETRY: Duration = Duration::from_secs(15);
const MAX_LOOKUPS: usize = 4;
const MAX_ENTRIES: usize = 1000;

type MigrationTask = (RemoteUpid, String, GuestKind, u32, Option<MigrationTarget>);

#[derive(Clone, Debug, PartialEq)]
struct LoggedTarget {
    node: String,
    address: String,
    cross_remote: bool,
}

#[derive(Debug, PartialEq)]
enum LogPrefix {
    AwaitingTarget,
    Unusable,
    Target(LoggedTarget),
}

enum Lookup {
    Pending,
    Retry,
    Done(Option<Box<(Remote, LoggedTarget)>>),
}

#[derive(Default)]
struct Lookups(HashMap<RemoteUpid, (Instant, Lookup)>);

impl Lookups {
    fn reserve<'a>(
        &mut self,
        tasks: impl IntoIterator<Item = &'a MigrationTask>,
        now: Instant,
    ) -> Vec<&'a MigrationTask> {
        let mut remotes: HashSet<_> = self
            .0
            .iter()
            .filter(|(_, (_, state))| matches!(state, Lookup::Pending))
            .map(|(upid, _)| upid.remote().to_string())
            .collect();
        let mut jobs = Vec::new();
        for task in tasks {
            if remotes.len() >= MAX_LOOKUPS {
                break;
            }
            let (upid, _, _, _, recorded) = task;
            if recorded.is_some() || remotes.contains(upid.remote()) {
                continue;
            }
            match self.0.get(upid) {
                Some((at, Lookup::Retry)) if now.duration_since(*at) >= LOG_RETRY => (),
                None => {
                    if self.0.len() >= MAX_ENTRIES {
                        let oldest = self
                            .0
                            .iter()
                            .filter(|(_, (_, state))| !matches!(state, Lookup::Pending))
                            .min_by_key(|(_, (at, _))| *at)
                            .map(|(upid, _)| upid.clone());
                        let Some(oldest) = oldest else { break };
                        self.0.remove(&oldest);
                    }
                }
                _ => continue,
            }
            self.0.insert(upid.clone(), (now, Lookup::Pending));
            remotes.insert(upid.remote().to_string());
            jobs.push(task);
        }
        jobs
    }
}

static LOOKUPS: LazyLock<Mutex<Lookups>> = LazyLock::new(Default::default);

/// Return running guest migrations, with the destination only if it is visible too.
pub(crate) async fn running_migrations(
    view: Option<String>,
    audit: Access,
) -> Result<Vec<RunningMigration>, Error> {
    let view = views::get_optional_view(view.as_deref(), audit.placement()?)?;
    let filters = TaskFilters {
        start: 0,
        limit: 0,
        errors: false,
        running: true,
        userfilter: None,
        since: None,
        until: None,
        typefilter: None,
        statusfilter: None,
    };
    let in_view = view.is_some();
    let tasks = select_tasks(
        filters,
        None,
        TaskScope::default(),
        audit.clone(),
        view.clone(),
        move |task, upid| {
            let NativeUpid::PveUpid(upid) = upid else {
                return None;
            };
            let (_, guest_type) = MIGRATION_WORKERS
                .into_iter()
                .find(|(worker, _)| *worker == upid.worker_type)?;
            // Outside a view, only expose the guest ID if it was the object checked for this task.
            let vmid = if in_view {
                upid.worker_id.as_deref().and_then(parse_vmid)?
            } else {
                guest_task_vmid(&upid)?
            };
            Some((
                task.upid,
                upid.node,
                guest_type,
                vmid,
                task.migration_target,
            ))
        },
    )
    .await?;

    let jobs = LOOKUPS.lock().unwrap().reserve(&tasks, Instant::now());
    for (upid, node, kind, vmid, _) in jobs {
        tokio::spawn(lookup_target(upid.clone(), node.clone(), *kind, *vmid));
    }

    let config = std::cell::OnceCell::new();
    let migrations = tasks
        .into_iter()
        .map(|(upid, node, guest_type, vmid, recorded)| {
            let target = recorded
                .or_else(|| {
                    let (source, logged) = {
                        let lookups = LOOKUPS.lock().unwrap();
                        let (_, Lookup::Done(Some(evidence))) = lookups.0.get(&upid)? else {
                            return None;
                        };
                        (**evidence).clone()
                    };
                    let (remotes, mapping) = config
                        .get_or_init(|| {
                            let (remotes, _) = pdm_config::remotes::config().ok()?;
                            Some((remotes, RemoteMappingCache::get()))
                        })
                        .as_ref()?;
                    if remotes.get(upid.remote()) != Some(&source) {
                        return None;
                    }
                    resolve_target(
                        remotes.iter().map(|(_, remote)| remote),
                        mapping,
                        upid.remote(),
                        &logged,
                        // Outside a view the caller may read the task log itself.
                        view.is_none(),
                    )
                })
                .filter(|target| {
                    if let Some(view) = &view {
                        target
                            .node
                            .as_deref()
                            .is_some_and(|node| view.is_node_included(&target.remote, node))
                    } else {
                        audit.may_audit(&["resource", &target.remote])
                            && target.node.as_deref().is_none_or(|node| {
                                audit.may_audit(&["resource", &target.remote, "node", node])
                            })
                    }
                });
            RunningMigration {
                remote: upid.remote().to_string(),
                node,
                guest_type,
                vmid,
                target_remote: target.as_ref().map(|target| target.remote.clone()),
                target_node: target.and_then(|target| target.node),
                upid,
            }
        })
        .collect();
    Ok(migrations)
}

async fn lookup_target(upid: RemoteUpid, node: String, kind: GuestKind, vmid: u32) {
    let read = async {
        let (remotes, _) = pdm_config::remotes::config()?;
        let source = crate::api::pve::get_remote(&remotes, upid.remote())?;
        let client = crate::api::pve::connect(source)?;
        let lines = client
            .get_task_log(&node, upid.upid(), None, Some(LOG_LINES), Some(0))
            .await?
            .data;
        Ok::<_, Error>(match parse_log(&lines, kind, vmid) {
            LogPrefix::AwaitingTarget => Lookup::Retry,
            LogPrefix::Unusable => Lookup::Done(None),
            LogPrefix::Target(target) => Lookup::Done(Some(Box::new((source.clone(), target)))),
        })
    };
    let read = std::panic::AssertUnwindSafe(read).catch_unwind();
    let state = match tokio::time::timeout(LOG_DEADLINE, read).await {
        Ok(Ok(Ok(state))) => state,
        Ok(Ok(Err(err))) => {
            log::debug!("could not read migration task log '{upid}': {err:#}");
            Lookup::Retry
        }
        _ => Lookup::Retry,
    };
    LOOKUPS
        .lock()
        .unwrap()
        .0
        .insert(upid, (Instant::now(), state));
}

fn parse_vmid(id: &str) -> Option<u32> {
    id.parse::<u32>().ok().filter(|&id| id > 0)
}

fn parse_log(lines: &[TaskLogLine], kind: GuestKind, vmid: u32) -> LogPrefix {
    let (guest, tunnel_worker) = match kind {
        GuestKind::Qemu => ("VM", "qmtunnel"),
        GuestKind::Lxc => ("CT", "vzmtunnel"),
    };
    let mut tunnel = None;
    for line in lines {
        let Some((_, message)) = line
            .t
            .split_once(' ')
            .and_then(|(_, rest)| rest.split_once(' '))
        else {
            continue;
        };
        if let Some(raw) = message.strip_prefix("remote: started tunnel worker ") {
            let upid = raw
                .strip_prefix('\'')
                .and_then(|raw| raw.strip_suffix('\''))
                .and_then(|raw| raw.parse::<PveUpid>().ok());
            // A cross-remote migration may use a different VMID at the destination.
            let Some(upid) = upid.filter(|upid| {
                upid.worker_type == tunnel_worker
                    && upid.worker_id.as_deref().and_then(parse_vmid).is_some()
            }) else {
                return LogPrefix::Unusable;
            };
            if tunnel.replace(upid.node).is_some() {
                return LogPrefix::Unusable;
            }
        } else if let Some(route) = message.strip_prefix("starting migration of ") {
            let target = (|| {
                let (id, target) = route.split_once(" to node '")?;
                let (kind, id) = id.split_once(' ')?;
                let (node, address) = target.strip_suffix(')')?.split_once("' (")?;
                if kind != guest
                    || parse_vmid(id) != Some(vmid)
                    || node.is_empty()
                    || tunnel
                        .as_deref()
                        .is_some_and(|tunnel_node| tunnel_node != node)
                {
                    return None;
                }
                Some(LoggedTarget {
                    node: node.to_string(),
                    address: address.to_string(),
                    cross_remote: tunnel.is_some(),
                })
            })();
            return target.map_or(LogPrefix::Unusable, LogPrefix::Target);
        }
    }

    // Preparation may write more than this prefix before it logs the destination.
    if lines.len() as u64 >= LOG_LINES {
        LogPrefix::Unusable
    } else {
        LogPrefix::AwaitingTarget
    }
}

/// `allow_portless` accepts a cross-remote address without the API port, which PVE does not log,
/// for callers who may read the task log and see the target remote anyway.
fn resolve_target<'a>(
    remotes: impl IntoIterator<Item = &'a Remote>,
    mapping: &RemoteMappingCache,
    source: &str,
    target: &LoggedTarget,
    allow_portless: bool,
) -> Option<MigrationTarget> {
    let authority = target.address.parse::<Authority>().ok();
    let (host, port) = if target.address.parse::<IpAddr>().is_ok() {
        (target.address.as_str(), None)
    } else {
        let authority = authority.as_ref()?;
        let port = authority.port_u16();
        if authority.as_str().contains('@')
            || (authority.as_str() != authority.host() && port.is_none())
        {
            return None;
        }
        (authority.host(), port)
    };
    // PVE logs the host, not the API port. A portless cross-remote route cannot distinguish
    // a configured endpoint from a different cluster behind the same address, so it must not
    // reveal a node to callers who could not read the log and the target remote themselves.
    if target.cross_remote && port.is_none() && !allow_portless {
        return None;
    }
    let host = host.trim_matches(['[', ']']);
    let mut endpoints = remotes
        .into_iter()
        .filter(|remote| remote.ty == RemoteType::Pve)
        .flat_map(|remote| remote.nodes.iter().map(move |node| (remote, node)))
        .filter(|(_, node)| {
            node.hostname.parse::<Authority>().is_ok_and(|endpoint| {
                endpoint
                    .host()
                    .trim_matches(['[', ']'])
                    .eq_ignore_ascii_case(host)
                    && port.is_none_or(|port| {
                        port == endpoint
                            .port_u16()
                            .unwrap_or(RemoteType::Pve.default_port())
                    })
            })
        });
    let (remote, endpoint) = endpoints.next()?;
    if endpoints.next().is_some()
        || (remote.id != source) != target.cross_remote
        || mapping
            .info_by_hostname(&remote.id, &endpoint.hostname)?
            .node_name()?
            != target.node
    {
        return None;
    }
    Some(MigrationTarget {
        remote: remote.id.clone(),
        node: Some(target.node.clone()),
    })
}

#[cfg(test)]
mod tests {
    use pdm_api_types::remotes::NodeUrl;

    use crate::remote_cache::{HostInfo, RemoteMapping};

    use super::*;

    fn log(lines: &[&str]) -> Vec<TaskLogLine> {
        lines
            .iter()
            .enumerate()
            .map(|(i, line)| TaskLogLine {
                n: (i + 1) as i64,
                t: format!("2026-11-29 01:00:00 {line}"),
            })
            .collect()
    }

    #[test]
    fn validates_guest_and_tunnel_in_the_log_prefix() {
        let route = "starting migration of VM 100 to node 'pve2' (192.0.2.2)";
        let tunnel = "remote: started tunnel worker 'UPID:pve2:00039E4D:002638B8:000003E8:qmtunnel:200:root@pam:'";
        let parse = |lines: &[&str]| parse_log(&log(lines), GuestKind::Qemu, 100);
        assert!(matches!(
            parse(&[route]),
            LogPrefix::Target(LoggedTarget {
                cross_remote: false,
                ..
            })
        ));
        assert!(matches!(
            parse(&[tunnel, route]),
            LogPrefix::Target(LoggedTarget {
                cross_remote: true,
                ..
            })
        ));
        assert_eq!(parse(&[tunnel]), LogPrefix::AwaitingTarget);
        assert_eq!(
            parse(&["no route yet"; LOG_LINES as usize]),
            LogPrefix::Unusable
        );
        for bad in [
            tunnel.replace("qmtunnel", "vzmtunnel"),
            tunnel.replace(":200:", ":bogus:"),
            tunnel.replace(":pve2:", ":pve3:"),
            "remote: started tunnel worker 'junk'".to_string(),
        ] {
            assert_eq!(parse(&[&bad, route]), LogPrefix::Unusable);
        }
        assert_eq!(parse(&[&route.replace("100", "101")]), LogPrefix::Unusable);
        assert_eq!(parse(&[&route.replace("VM", "CT")]), LogPrefix::Unusable);
    }

    #[test]
    fn requires_a_unique_cached_node_and_endpoint() {
        let remote = |id: &str, hostname: &str| Remote {
            id: id.into(),
            ty: RemoteType::Pve,
            nodes: vec![
                NodeUrl {
                    hostname: hostname.into(),
                    fingerprint: None,
                }
                .into(),
            ],
            authid: "root@pam".parse().unwrap(),
            token: String::new(),
            web_url: None,
            folder: None,
            disable: None,
        };
        let source = remote("source", "192.0.2.1");
        let target = remote("target", "192.0.2.2:8006");
        let gateway = remote("gateway", "192.0.2.2:8443");
        let duplicate = remote("duplicate", "192.0.2.2");
        let mut cache = RemoteMappingCache::default();
        let mut mapped = RemoteMapping::new(RemoteType::Pve);
        let endpoint = &target.nodes[0].hostname;
        mapped
            .hosts
            .insert(endpoint.clone(), HostInfo::new(endpoint.clone()));
        mapped.set_node_name(endpoint, Some("pve2".to_string()));
        cache.remotes.insert(target.id.clone(), mapped);

        let mut logged = LoggedTarget {
            node: "pve2".into(),
            address: "192.0.2.2".into(),
            cross_remote: true,
        };
        assert_eq!(
            resolve_target([&source, &target], &cache, "source", &logged, false),
            None
        );
        // without the port only for callers who may see both remotes, and only if unique
        assert_eq!(
            resolve_target([&source, &target], &cache, "source", &logged, true),
            Some(MigrationTarget {
                remote: "target".into(),
                node: Some("pve2".into())
            })
        );
        assert_eq!(
            resolve_target(
                [&source, &target, &gateway],
                &cache,
                "source",
                &logged,
                true
            ),
            None
        );
        logged.address = "192.0.2.2:8006".into();
        assert_eq!(
            resolve_target(
                [&source, &target, &gateway],
                &cache,
                "source",
                &logged,
                false
            ),
            Some(MigrationTarget {
                remote: "target".into(),
                node: Some("pve2".into())
            })
        );
        assert_eq!(
            resolve_target(
                [&source, &target, &duplicate],
                &cache,
                "source",
                &logged,
                false
            ),
            None
        );
        logged.node = "unmapped".into();
        assert_eq!(
            resolve_target([&source, &target], &cache, "source", &logged, false),
            None
        );
        logged.node = "pve2".into();
        logged.address = "192.0.2.2".into();
        logged.cross_remote = false;
        assert!(resolve_target([&source, &target], &cache, "target", &logged, false).is_some());
        assert_eq!(
            resolve_target(
                [&source, &target, &gateway],
                &cache,
                "target",
                &logged,
                false
            ),
            None
        );
    }

    #[test]
    fn admission_reserves_one_slot_per_remote_and_keeps_pending_entries() {
        let task = |remote: &str, id: usize| {
            let upid =
                format!("{remote}!UPID:pve:00039E4D:002638B8:000003E8:qmigrate:{id}:root@pam:");
            (
                upid.parse().unwrap(),
                "pve".into(),
                GuestKind::Qemu,
                id as u32,
                None,
            )
        };
        let tasks = [
            task("pve0", 100),
            task("pve0", 101),
            task("pve1", 100),
            task("pve2", 100),
            task("pve3", 100),
            task("pve4", 100),
        ];
        let now = Instant::now();
        let mut lookups = Lookups::default();
        for i in 0..MAX_ENTRIES {
            lookups
                .0
                .insert(task("old", i).0, (now, Lookup::Done(None)));
        }
        assert_eq!(
            lookups.reserve(&tasks, now),
            [&tasks[0], &tasks[2], &tasks[3], &tasks[4]]
        );
        assert_eq!(lookups.0.len(), MAX_ENTRIES);
        assert!(lookups.reserve(&tasks, now).is_empty());
        lookups.0.insert(tasks[0].0.clone(), (now, Lookup::Retry));
        assert_eq!(lookups.reserve([&tasks[0], &tasks[5]], now), [&tasks[5]]);
        assert!(matches!(
            lookups.0.get(&tasks[2].0),
            Some((_, Lookup::Pending))
        ));
    }
}
