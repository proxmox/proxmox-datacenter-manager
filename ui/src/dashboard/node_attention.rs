use anyhow::Error;
use pdm_api_types::PRIV_RESOURCE_AUDIT;
use pdm_api_types::remote_updates::{
    NodeUpdateStatus, NodeUpdateSummary, RemoteUpdateStatus, UpdateSummary,
};
use pdm_api_types::remotes::RemoteType;
use pdm_api_types::resource::{PveNodeHaState, RemoteResources, Resource};
use proxmox_yew_comp::{AclContext, Status, utils::render_epoch};
use pwt::prelude::*;
use pwt::widget::{ActionIcon, Column, Fa, Panel, Row, Tooltip, container::span, error_message};

use super::loading_column;
use crate::{LoadResult, compare_package_versions};

// Allow two scheduled six-hour update refreshes before treating an observation as stale.
fn current(node: &NodeUpdateSummary, now: i64) -> bool {
    node.status == NodeUpdateStatus::Success
        && node.last_refresh > 0
        && (-300..=12 * 3600).contains(&now.saturating_sub(node.last_refresh))
}

fn has_nodes(inventory: &[RemoteResources]) -> bool {
    inventory.iter().any(|remote| !remote.resources.is_empty())
}

pub(super) fn panel(
    inventory: &LoadResult<Vec<RemoteResources>, Error>,
    updates: &LoadResult<(bool, UpdateSummary), Error>,
    acl: &AclContext,
    open: Callback<(String, Resource)>,
) -> Panel {
    // min-height wins over max-height, so the cap only applies when no taller sibling stretches
    // the row
    let mut panel = Panel::new().max_height("22em").min_height("100%");
    if let Some(err) = &inventory.error {
        return panel.with_child(error_message(&crate::error_text(err)));
    }
    let Some(inventory) = &inventory.data else {
        return panel.with_child(loading_column());
    };
    let summary = if let Some(err) = &updates.error {
        panel.add_child(error_message(&crate::error_text(err)));
        None
    } else {
        updates
            .data
            .as_ref()
            .and_then(|(with_kernel, summary)| with_kernel.then_some(summary))
    };
    let now = (js_sys::Date::now() / 1000.0) as i64;
    let mut rows = Column::new().class(pwt::css::FlexFit).padding(2).gap(2);
    let mut empty = true;
    for remote in inventory {
        let id = remote.remote.as_str();
        if let Some(err) = &remote.error {
            rows.add_child(
                Row::new()
                    .gap(2)
                    .class(pwt::css::AlignItems::Center)
                    .with_child(Fa::from(Status::Error).fixed_width())
                    .with_child(
                        Column::new()
                            .class("pwt-flex-fill")
                            .with_child(span(id.to_owned()).class("pwt-font-title-small"))
                            .with_child(
                                span(tr!("Inventory unavailable ({0})", err))
                                    .class("pwt-font-body-small")
                                    .style("opacity", "0.75"),
                            ),
                    ),
            );
            empty = false;
            continue;
        }
        let may_open = acl.check_privs(&["resource", id], PRIV_RESOURCE_AUDIT);
        let packages = summary
            .and_then(|s| s.remotes.get(id))
            .filter(|r| r.status == RemoteUpdateStatus::Success);
        let may_audit_packages = |name: &str| {
            may_open
                && acl.check_privs(
                    &["resource", id, "node", name, "system"],
                    PRIV_RESOURCE_AUDIT,
                )
        };
        let observation = |name: &str| packages?.nodes.get(name);
        let highest = crate::remotes::highest_product_version(remote.resources.iter().filter_map(
            |resource| {
                if !matches!(resource, Resource::PveNode(_)) || !may_audit_packages(resource.name())
                {
                    return None;
                }
                observation(resource.name())
                    .filter(|node| current(node, now))?
                    .product_version(RemoteType::Pve)
            },
        ));
        for resource in &remote.resources {
            let mut reasons = Vec::new();
            let mut critical = false;
            match resource.status() {
                "online" => (),
                "offline" => {
                    critical = true;
                    reasons.push(tr!("Offline"));
                }
                _ => reasons.push(tr!("Node status unknown")),
            }
            if let Resource::PveNode(node) = resource {
                match &node.ha_state {
                    Some(PveNodeHaState::Maintenance) => reasons.push(tr!("HA Maintenance")),
                    Some(PveNodeHaState::Fence) => {
                        critical = true;
                        reasons.push(tr!("HA fencing needed"));
                    }
                    Some(PveNodeHaState::Gone) => {
                        critical = true;
                        reasons.push(tr!("Missing from HA membership"));
                    }
                    Some(PveNodeHaState::Unknown | PveNodeHaState::Other(_)) => {
                        reasons.push(tr!("HA state unknown"))
                    }
                    _ => (),
                }
            }
            let check_packages = may_audit_packages(resource.name());
            let node = observation(resource.name()).filter(|_| check_packages);
            let checked = node
                .filter(|node| node.last_refresh > 0)
                .map(|node| render_epoch(node.last_refresh));
            match node {
                Some(node) if current(node, now) => {
                    if matches!(resource, Resource::PveNode(_)) {
                        match (node.product_version(RemoteType::Pve), highest) {
                            (Some(version), Some(peer))
                                if compare_package_versions(version, peer).is_lt() =>
                            {
                                reasons.push(tr!("Version {0}, newest peer {1}", version, peer))
                            }
                            (None, _) => reasons.push(tr!("Product version unknown")),
                            _ => (),
                        }
                    }
                    match &node.kernel {
                        Some(kernel) => {
                            if let Some(newer) = &kernel.newer {
                                reasons.push(tr!(
                                    "Kernel {0} running, {1} installed",
                                    kernel.running,
                                    newer
                                ));
                            }
                        }
                        None => reasons.push(tr!("Kernel comparison unavailable")),
                    }
                }
                Some(node) if node.status == NodeUpdateStatus::Success => {
                    reasons.push(tr!("Package data stale"))
                }
                _ if check_packages && summary.is_some() => {
                    reasons.push(tr!("Package data unavailable"))
                }
                _ => (),
            }
            if reasons.is_empty() {
                continue;
            }
            empty = false;
            let name = match resource {
                Resource::PbsNode(_) => id.to_string(),
                _ => format!("{id} - {}", resource.name()),
            };
            let status = if critical {
                Status::Error
            } else {
                Status::Warning
            };
            let mut details = Column::new()
                .class("pwt-flex-fill")
                .with_child(span(name).class("pwt-font-title-small"));
            for reason in reasons {
                details.add_child(
                    span(reason)
                        .class("pwt-font-body-small")
                        .style("opacity", "0.75"),
                );
            }
            rows.add_child(
                Row::new()
                    .gap(2)
                    .class(pwt::css::AlignItems::Center)
                    .with_child(Fa::from(status).fixed_width())
                    .with_child(details.attribute(
                        "title",
                        checked.map(|time| tr!("Packages last checked: {0}", time)),
                    ))
                    .with_optional_child(may_open.then(|| {
                        let target = (id.to_string(), resource.clone());
                        Tooltip::new(
                            ActionIcon::new("fa fa-chevron-right")
                                .on_activate(open.reform(move |_| target.clone())),
                        )
                        .tip(tr!("Open Node"))
                    })),
            );
        }
    }
    if summary.is_none() && updates.error.is_none() {
        rows.add_child(loading_column());
    } else if empty && updates.error.is_none() {
        if !has_nodes(inventory) {
            return panel.with_child(super::empty_panel_message(tr!("No nodes available")));
        }
        return panel.with_child(super::status_column(
            Status::Success.into(),
            tr!("No nodes needing attention"),
        ));
    }
    panel.with_child(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn healthy_state_requires_nodes_in_scope() {
        let mut inventory = [RemoteResources {
            remote: "pbs".into(),
            resources: Vec::new(),
            error: None,
        }];
        assert!(!has_nodes(&inventory));
        inventory[0].resources.push(Resource::PbsNode(
            pdm_api_types::resource::PbsNodeResource {
                id: "remote/pbs/node/pbs".into(),
                name: "pbs".into(),
                uptime: 100,
                cpu: 0.0,
                maxcpu: 1.0,
                mem: 0,
                maxmem: 1024,
            },
        ));
        assert!(has_nodes(&inventory));
    }

    #[test]
    fn only_compare_recent_successes() {
        let mut node: NodeUpdateSummary = serde_json::from_value(serde_json::json!({
            "number-of-updates": 0, "last-refresh": 100, "status": "success"
        }))
        .unwrap();
        assert!(current(&node, 100 + 12 * 3600));
        assert!(!current(&node, 101 + 12 * 3600));
        node.last_refresh = 1000;
        assert!(current(&node, 999));
        assert!(current(&node, 700));
        assert!(!current(&node, 699));
        node.status = NodeUpdateStatus::Error;
        assert!(!current(&node, 1000));
    }
}
