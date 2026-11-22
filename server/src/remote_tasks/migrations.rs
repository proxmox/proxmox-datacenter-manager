use anyhow::Error;

use pdm_api_types::firewall::GuestKind;
use pdm_api_types::{NativeUpid, RemoteUpid, RunningMigration, TaskFilters};

use crate::views::{self, View};

use super::{TaskScope, select_tasks};

pub(super) const MIGRATION_WORKERS: [(&str, GuestKind); 2] =
    [("qmigrate", GuestKind::Qemu), ("vzmigrate", GuestKind::Lxc)];

/// Return running guest migrations, with the destination only if it is visible too.
pub async fn running_migrations(
    view: Option<String>,
    check_privs: impl Fn(&str) -> bool + Clone + Send + 'static,
) -> Result<Vec<RunningMigration>, Error> {
    let view = views::get_optional_view(view.as_deref())?;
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
    let source_privs = check_privs.clone();
    select_tasks(
        filters,
        None,
        TaskScope::default(),
        move |upid: &RemoteUpid| source_privs(upid.remote()),
        view.clone(),
        move |task, upid| {
            let NativeUpid::PveUpid(upid) = upid else {
                return None;
            };
            let (_, guest_type) = MIGRATION_WORKERS
                .into_iter()
                .find(|(worker, _)| *worker == upid.worker_type)?;
            let vmid = upid.worker_id?.parse().ok()?;
            let target = task.migration_target.filter(|target| {
                target_visible(
                    view.as_ref(),
                    &check_privs,
                    &target.remote,
                    target.node.as_deref(),
                )
            });
            Some(RunningMigration {
                remote: task.upid.remote().to_string(),
                node: upid.node,
                guest_type,
                vmid,
                target_remote: target.as_ref().map(|target| target.remote.clone()),
                target_node: target.and_then(|target| target.node),
                upid: task.upid,
            })
        },
    )
    .await
}

/// Whether the target of a migration is visible: through a view that includes the target node, or
/// else with the privileges on the target remote.
fn target_visible(
    view: Option<&View>,
    check_privs: impl Fn(&str) -> bool,
    remote: &str,
    node: Option<&str>,
) -> bool {
    match view {
        Some(view) => node.is_some_and(|node| view.is_node_included(remote, node)),
        None => check_privs(remote),
    }
}
