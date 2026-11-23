use anyhow::Error;
use proxmox_human_byte::HumanByte;
use proxmox_yew_comp::{GuestState, Status};
use pwt::css::{AlignItems, FontStyle, Opacity};
use pwt::prelude::*;
use pwt::widget::{ActionIcon, Column, Container, Fa, Meter, Row};

use pdm_api_types::resource::{
    CpuStatistics, NodeStatusCount, PbsDatastoreStatusCount, ResourcesStatus,
};
use pdm_api_types::{MemoryStatus, StorageStatus};
use pdm_search::{Search, SearchTerm};

use super::CatalogFolder;
use crate::LoadResult;
use crate::dashboard::{create_guest_search_term, create_pbs_datastores_status_search_term};

pub(super) fn status_message(
    result: &LoadResult<ResourcesStatus, Error>,
    last: Option<&str>,
) -> Option<String> {
    let error = crate::error_text(result.error.as_ref()?);
    Some(match last {
        Some(time) => tr!("Showing status from {0}: {1}", time, error),
        None => tr!("Status unavailable: {0}", error),
    })
}

/// Limit `search` to the folder's subtree.
fn scoped(folder: &str, mut search: Search) -> Search {
    search.add_term(
        SearchTerm::new(folder.to_owned())
            .category(Some("folder"))
            .optional(false),
    );
    search
}

fn section(icon: &str, title: String, count: Option<u64>, rows: Vec<Html>) -> Html {
    let heading = Row::new()
        .class(FontStyle::TitleMedium)
        .class(AlignItems::Baseline)
        .gap(2)
        .with_child(Fa::new(icon).fixed_width())
        .with_child(
            Container::from_tag("span")
                .class("pwt-text-truncate")
                .attribute("title", title.clone())
                .with_child(title),
        )
        .with_optional_child(count.map(|count| {
            Container::from_tag("span")
                .class("pdm-folder-count")
                .with_child(count)
        }));
    let mut section = Column::new()
        .class("pdm-folder-section")
        .with_child(heading);
    section.add_children(rows);
    section.into()
}

/// A row with an optional leading icon, the label, the value, which is "-" while unknown, and a
/// slot at the end for the action or state of the row.
fn row(lead: Option<Fa>, label: String, value: Option<Html>, dim: bool, slot: Option<Html>) -> Row {
    let unknown = value.is_none();
    Row::new()
        .class("pdm-folder-row")
        .class(AlignItems::Center)
        .gap(2)
        .with_optional_child(lead.map(|icon| {
            icon.fixed_width()
                .class(unknown.then_some(Opacity::Quarter))
        }))
        .with_child(
            Container::new()
                .class("pdm-folder-label")
                .class("pwt-text-truncate")
                .attribute("title", label.clone())
                .with_child(label),
        )
        .with_child(
            Container::new()
                .class("pdm-folder-value")
                .class(dim.then_some("pdm-folder-zero"))
                .with_child(value.unwrap_or_else(|| html! {"-"})),
        )
        .with_child(
            Container::new()
                .class("pdm-folder-slot")
                .with_optional_child(slot),
        )
}

/// A row with a search for what it counts.
fn count_row(
    icon: Fa,
    label: String,
    count: Option<u64>,
    search: Search,
    on_search: &Callback<Search>,
) -> Html {
    let on_search = on_search.clone();
    let search = ActionIcon::new("fa fa-search")
        .aria_label(tr!("Search"))
        .disabled(count.is_none())
        .on_activate(move |_| on_search.emit(search.clone()));
    let dim = count == Some(0);
    let value = count.map(|count| count.into());
    row(Some(icon), label, value, dim, Some(search.into())).into()
}

/// A row whose state shows in the slot.
fn state_row(label: String, value: Option<Html>, warning: Option<bool>) -> Html {
    let state = warning.map(|warning| match warning {
        true => Fa::from(Status::Warning),
        false => Fa::from(Status::Success),
    });
    row(None, label, value, false, state.map(Html::from)).into()
}

fn nodes_row(label: String, nodes: Option<&NodeStatusCount>) -> Html {
    let value = nodes.map(|nodes| {
        let total = nodes.online + nodes.offline + nodes.unknown;
        let text = if nodes.online == total {
            tr!("{0} online", nodes.online)
        } else {
            tr!("{0} of {1} online", nodes.online, total)
        };
        let detail = tr!(
            "{0} online, {1} offline, {2} unknown",
            nodes.online,
            nodes.offline,
            nodes.unknown
        );
        html! { <span title={detail}>{text}</span> }
    });
    let warning = nodes.map(|nodes| nodes.offline + nodes.unknown > 0);
    state_row(label, value, warning)
}

/// Which products the page shows: those of the remotes the catalog lists in the folder's subtree,
/// and those the scoped status counts objects of, which a grant on an object shows without its
/// remote.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Products {
    pub pve: bool,
    pub pbs: bool,
}

impl Products {
    pub(super) fn of(folder: &CatalogFolder, status: Option<&ResourcesStatus>) -> Self {
        let nodes = |n: &NodeStatusCount| n.online + n.offline + n.unknown > 0;
        let pve = |s: &ResourcesStatus| {
            nodes(&s.pve_nodes)
                || guest_total(s) > 0
                || s.storages.available + s.storages.unknown > 0
        };
        let pbs = |s: &ResourcesStatus| {
            let d = &s.pbs_datastores;
            nodes(&s.pbs_nodes) || datastore_total(d) + d.unknown.unwrap_or_default() > 0
        };
        Self {
            pve: folder.pve_remotes() > 0 || status.is_some_and(pve),
            pbs: folder.pbs_remotes() > 0 || status.is_some_and(pbs),
        }
    }
}

/// The remotes that answered and all queried ones, of which only the latter include the failed.
fn reachable(status: &ResourcesStatus) -> (u64, u64) {
    (status.remotes, status.remotes + status.failed_remotes)
}

fn remotes_section(
    folder: &CatalogFolder,
    products: Products,
    status: Option<&ResourcesStatus>,
) -> Html {
    let reachable = status.map(|status| {
        let (reachable, total) = reachable(status);
        let href = format!("{}/remotes", folder.href());
        let text = tr!("{0} of {1}", reachable, total);
        html! { <a class="pdm-text-link" {href}>{text}</a> }
    });
    let warning = status.map(|status| status.failed_remotes > 0);
    let mut rows = vec![state_row(tr!("Reachable"), reachable, warning)];
    if products.pve {
        let nodes = status.map(|s| &s.pve_nodes);
        rows.push(nodes_row(tr!("Virtual Environment Nodes"), nodes));
    }
    if products.pbs {
        let nodes = status.map(|s| &s.pbs_nodes);
        rows.push(nodes_row(tr!("Backup Server Nodes"), nodes));
    }
    let count = Some(folder.remote_count() as u64);
    section("server", tr!("Remotes"), count, rows)
}

fn guests_section(
    folder: &str,
    status: Option<&ResourcesStatus>,
    on_search: &Callback<Search>,
) -> Html {
    let count = |get: fn(&ResourcesStatus) -> u64| status.map(get);
    let search = |state, template| scoped(folder, create_guest_search_term(None, state, template));
    let mut rows = vec![
        count_row(
            Fa::from(GuestState::Running),
            tr!("running"),
            count(|s| s.qemu.running + s.lxc.running),
            search(Some("running"), Some(false)),
            on_search,
        ),
        count_row(
            Fa::from(GuestState::Stopped),
            tr!("stopped"),
            count(|s| s.qemu.stopped + s.lxc.stopped),
            search(Some("stopped"), Some(false)),
            on_search,
        ),
    ];
    let templates = count(|s| s.qemu.template + s.lxc.template).filter(|n| *n > 0);
    if templates.is_some() {
        rows.push(count_row(
            Fa::from(GuestState::Template),
            tr!("Template"),
            templates,
            search(None, Some(true)),
            on_search,
        ));
    }
    let unknown = count(|s| s.qemu.unknown + s.lxc.unknown).filter(|n| *n > 0);
    if unknown.is_some() {
        rows.push(count_row(
            Fa::from(GuestState::Unknown),
            tr!("Unknown"),
            unknown,
            search(Some("unknown"), None),
            on_search,
        ));
    }
    section("desktop", tr!("Guests"), status.map(guest_total), rows)
}

fn guest_total(status: &ResourcesStatus) -> u64 {
    let (qemu, lxc) = (&status.qemu, &status.lxc);
    qemu.running
        + qemu.stopped
        + qemu.template
        + qemu.unknown
        + lxc.running
        + lxc.stopped
        + lxc.template
        + lxc.unknown
}

fn datastore_total(d: &PbsDatastoreStatusCount) -> u64 {
    d.online
        + d.error.unwrap_or_default()
        + d.under_maintenance.unwrap_or_default()
        + d.not_mounted.unwrap_or_default()
}

/// A usage in percent, whole, and both amounts in the unit of the total, with one decimal.
fn usage(used: u64, total: u64) -> (Option<f32>, String) {
    if total == 0 {
        return (None, tr!("N/A"));
    }
    let ratio = used as f64 / total as f64;
    let total = HumanByte::from(total);
    let used = used as f64 / total.unit.factor();
    let text = tr!(
        "{0}% ({1} of {2})",
        format!("{:.0}", ratio * 100.),
        format!("{used:.1}"),
        format!("{:.1} {}", total.size, total.unit),
    );
    (Some(ratio as f32), text)
}

/// A usage with its type icon in the slot and its meter below, both empty while unknown.
fn meter_row(label: String, icon: &str, usage: Option<(Option<f32>, String)>) -> Html {
    let icon = Fa::new(icon).class(usage.is_none().then_some(Opacity::Quarter));
    let ratio = usage.as_ref().and_then(|(ratio, _)| *ratio);
    // the longest values of the summary, which a narrow section can cut
    let value = usage.map(|(_, text)| html! { <span title={text.clone()}>{text}</span> });
    Column::new()
        .class("pdm-folder-meter")
        .with_child(row(None, label, value, false, Some(icon.into())))
        .with_child(
            Meter::new()
                .low(0.8)
                .high(0.9)
                .optimum(0.)
                .animated(true)
                .value(ratio.unwrap_or(0.)),
        )
        .into()
}

fn usage_section(
    title: String,
    stats: Option<(&CpuStatistics, &MemoryStatus, &StorageStatus)>,
) -> Html {
    let cpu = stats.map(|(cpu, _, _)| {
        if cpu.max > 0. {
            let ratio = cpu.used / cpu.max;
            let text = tr!(
                "{0}% of {n} core" | "{0}% of {n} cores" % cpu.max.round() as u64,
                format!("{:.0}", 100. * ratio)
            );
            (Some(ratio as f32), text)
        } else {
            (None, tr!("N/A"))
        }
    });
    let memory = stats.map(|(_, mem, _)| usage(mem.used, mem.total));
    let storage = stats.map(|(_, _, disk)| usage(disk.used, disk.total));
    let rows = vec![
        meter_row(tr!("CPU"), "cpu", cpu),
        meter_row(tr!("Memory"), "memory", memory),
        meter_row(tr!("Storage"), "database", storage),
    ];
    section("tachometer", title, None, rows)
}

fn datastores_section(
    folder: &str,
    status: Option<&ResourcesStatus>,
    on_search: &Callback<Search>,
) -> Html {
    let datastores = status.map(|s| &s.pbs_datastores);
    let count = |get: fn(&PbsDatastoreStatusCount) -> u64| datastores.map(get);
    let search = |term| scoped(folder, create_pbs_datastores_status_search_term(term));
    let mut rows = vec![
        count_row(
            Fa::from(Status::Success),
            tr!("Online"),
            count(|d| d.online),
            search(Some(("online", "status"))),
            on_search,
        ),
        count_row(
            Fa::from(Status::Error),
            tr!("Error"),
            count(|d| d.error.unwrap_or_default()),
            search(Some(("error", "status"))),
            on_search,
        ),
        count_row(
            Fa::new("wrench"),
            tr!("Under Maintenance"),
            count(|d| d.under_maintenance.unwrap_or_default()),
            search(Some(("under-maintenance", "status"))),
            on_search,
        ),
        count_row(
            Fa::from(Status::Warning),
            tr!("High usage"),
            count(|d| d.high_usage.unwrap_or_default()),
            search(Some(("high-usage", "property"))),
            on_search,
        ),
    ];
    let not_mounted = count(|d| d.not_mounted.unwrap_or_default()).filter(|n| *n > 0);
    if not_mounted.is_some() {
        rows.push(count_row(
            Fa::new("plug"),
            tr!("Not Mounted"),
            not_mounted,
            search(Some(("not-mounted", "status"))),
            on_search,
        ));
    }
    let unknown = count(|d| d.unknown.unwrap_or_default()).filter(|n| *n > 0);
    if unknown.is_some() {
        rows.push(count_row(
            Fa::from(Status::Unknown),
            tr!("Unknown"),
            unknown,
            search(Some(("unknown", "property"))),
            on_search,
        ));
    }
    section("database", tr!("Datastores"), count(datastore_total), rows)
}

/// The health of the folder's subtree in sections side by side: remotes, guests, resource usage
/// per product and datastores, each only for the products the page shows.
pub(super) fn summary(
    folder: &CatalogFolder,
    status: Option<&ResourcesStatus>,
    on_search: Callback<Search>,
) -> Option<Html> {
    let products = Products::of(folder, status);
    if !products.pve && !products.pbs {
        return None;
    }
    let path = folder.path();
    let mut sections = vec![remotes_section(folder, products, status)];
    if products.pve {
        sections.push(guests_section(path, status, &on_search));
        let stats = status.map(|s| (&s.pve_cpu_stats, &s.pve_memory_stats, &s.pve_storage_stats));
        sections.push(usage_section(tr!("Virtual Environment Usage"), stats));
    }
    if products.pbs {
        let stats = status.map(|s| (&s.pbs_cpu_stats, &s.pbs_memory_stats, &s.pbs_storage_stats));
        sections.push(usage_section(tr!("Backup Server Usage"), stats));
        sections.push(datastores_section(path, status, &on_search));
    }
    Some(
        Container::new()
            .class("pdm-folder-summary")
            .style("--pdm-sections", sections.len().to_string())
            .children(sections)
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::test_catalog;
    use serde_json::json;

    #[test]
    fn failed_remotes_count_once() {
        let status = |remotes, failed_remotes| ResourcesStatus {
            remotes,
            failed_remotes,
            ..Default::default()
        };
        assert_eq!(reachable(&status(1, 1)), (1, 2));
        assert_eq!(reachable(&status(0, 2)), (0, 2));
        assert_eq!(reachable(&status(3, 0)), (3, 3));
    }

    #[test]
    fn objects_granted_without_their_remote_show_their_product() {
        let catalog = test_catalog(json!({
            "folders": [{"folder": "site", "ancestor-only": false}],
            "remotes": [],
        }));
        let folder = catalog.folder("site").unwrap();
        let mut status = ResourcesStatus::default();
        let none = Products {
            pve: false,
            pbs: false,
        };
        assert!(Products::of(folder, None) == none && Products::of(folder, Some(&status)) == none);
        status.qemu.running = 1;
        assert!(
            Products::of(folder, Some(&status))
                == Products {
                    pve: true,
                    pbs: false
                }
        );
    }
}
