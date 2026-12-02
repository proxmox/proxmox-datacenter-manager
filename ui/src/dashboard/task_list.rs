use anyhow::Error;
use pdm_api_types::{
    RemoteUpid, RunningMigration, TaskFilters, TaskListItem, TaskStateType, views::TaskListMode,
};
use proxmox_yew_comp::{
    AclContext,
    utils::{format_duration_human, render_epoch},
};
use pwt::css::{AlignItems, Flex, FlexFit, TextTruncate};
use pwt::prelude::*;
use pwt::widget::{ActionIcon, Column, Panel, Row, Tooltip, container::span, error_message};

use super::{loading_column, map::migration_guest};
use crate::LoadResult;

const LIST_LIMIT: usize = 10;
pub(super) type OpenTask = Callback<(RemoteUpid, Option<i64>)>;

pub(super) fn filters(mode: TaskListMode, since: i64) -> TaskFilters {
    TaskFilters {
        limit: LIST_LIMIT as u64,
        running: mode == TaskListMode::Running,
        since: (mode == TaskListMode::Failed).then_some(since),
        statusfilter: (mode == TaskListMode::Failed).then(|| vec![TaskStateType::Error]),
        ..Default::default()
    }
}

fn list<T>(
    result: Option<&LoadResult<Vec<T>, Error>>,
    empty: String,
    row: impl Fn(&T) -> Row,
) -> Panel {
    // min-height wins over max-height, so the cap only applies when no taller sibling stretches
    // the row
    let mut panel = Panel::new().max_height("22em").min_height("100%");
    match result {
        Some(LoadResult {
            error: Some(err), ..
        }) => panel.add_child(error_message(&crate::error_text(err))),
        Some(LoadResult {
            data: Some(items), ..
        }) => {
            let mut rows = Column::new().class(FlexFit).padding(2).gap(2);
            if items.is_empty() {
                rows.add_child(empty);
            }
            for item in items {
                rows.add_child(row(item));
            }
            panel.add_child(rows);
        }
        _ => panel.add_child(loading_column()),
    }
    panel
}

fn open_task(acl: &AclContext, upid: RemoteUpid, endtime: Option<i64>, open: &OpenTask) -> Tooltip {
    let allowed = crate::tasks::may_read_task(acl, &upid);
    Tooltip::new(
        ActionIcon::new("fa fa-chevron-right")
            .disabled(!allowed)
            .on_activate(open.reform(move |_| (upid.clone(), endtime))),
    )
    .class(Flex::None)
    .tip(if allowed {
        tr!("Open Task")
    } else {
        tr!(
            "Requires the {0} privilege on the task target",
            "Resource.Audit"
        )
    })
}

pub(super) fn tasks_panel(
    result: Option<&LoadResult<Vec<TaskListItem>, Error>>,
    mode: TaskListMode,
    acl: &AclContext,
    open: OpenTask,
) -> Panel {
    let now = (js_sys::Date::now() / 1000.0) as i64;
    let empty = if mode == TaskListMode::Failed {
        tr!("No failed tasks")
    } else {
        tr!("No running tasks")
    };
    list(result, empty, |task| {
        let detail = if mode == TaskListMode::Running {
            format_duration_human((now - task.starttime).max(0) as f64)
        } else {
            task.status.clone().unwrap_or_else(|| tr!("Unknown"))
        };
        let description = crate::tasks::format_optional_remote_upid(&task.upid, true);
        let title = tr!(
            "{0} (started {1})",
            description,
            render_epoch(task.starttime)
        );
        Row::new()
            .gap(2)
            .class(AlignItems::Center)
            // Long task text must not set the minimum width of the dashboard's flex item.
            .style("contain", "inline-size")
            .with_child(
                span(description)
                    .class(TextTruncate)
                    .min_width(0)
                    .max_width("50%")
                    .attribute("title", title),
            )
            .with_child(
                span(&detail)
                    .class(TextTruncate)
                    .min_width(0)
                    .style("flex", "1 1 0")
                    .attribute("title", detail),
            )
            .with_optional_child(
                task.upid
                    .parse()
                    .ok()
                    .map(|upid| open_task(acl, upid, task.endtime, &open)),
            )
    })
}

pub(super) fn migrations_panel(
    result: &LoadResult<Vec<RunningMigration>, Error>,
    acl: &AclContext,
    open: OpenTask,
) -> Panel {
    list(Some(result), tr!("No running migrations"), |migration| {
        let destination = match (&migration.target_remote, &migration.target_node) {
            (Some(remote), Some(node)) => format!("{remote}/{node}"),
            (Some(remote), None) => remote.clone(),
            _ => tr!("Unknown destination"),
        };
        Row::new()
            .gap(2)
            .class(AlignItems::Center)
            .with_child(span(migration_guest(migration)))
            .with_child(span(tr!(
                "{0}/{1} to {2}",
                migration.remote,
                migration.node,
                destination
            )))
            .with_flex_spacer()
            .with_child(open_task(acl, migration.upid.clone(), None, &open))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_list_filters() {
        let failed = filters(TaskListMode::Failed, 123);
        assert_eq!(failed.since, Some(123));
        assert!(matches!(
            failed.statusfilter.as_deref(),
            Some([TaskStateType::Error])
        ));
        assert!(!failed.running);
        let running = filters(TaskListMode::Running, 123);
        assert!(running.since.is_none() && running.statusfilter.is_none() && running.running);
    }
}
