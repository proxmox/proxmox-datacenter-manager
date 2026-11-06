use std::rc::Rc;

use anyhow::Error;
use yew::virtual_dom::{VComp, VNode};
use yew_router::AnyRoute;
use yew_router::prelude::RouterScopeExt;

use proxmox_yew_comp::Status;
use pwt::css::TextAlign;
use pwt::prelude::*;
use pwt::state::SharedState;
use pwt::widget::{Container, Fa, ListTile, Panel, error_message};

use pdm_api_types::ceph::{CephClusterListEntry, CephClusterState};

use crate::LoadResult;
use crate::ceph::clusters::health_cell;
use crate::ceph::renderer::ceph_muted_icon;
use crate::dashboard::{
    create_title_with_icon, empty_panel_message, interactive_tile, loading_column, tile_list,
};

/// Number of clusters by their health, as shown in the Ceph cluster list, and of those with
/// muted health checks, which Ceph leaves out of the health.
#[derive(Clone, Default, PartialEq)]
struct HealthCounts {
    ok: u64,
    warning: u64,
    error: u64,
    unknown: u64,
    muted: u64,
}

impl From<&[CephClusterListEntry]> for HealthCounts {
    fn from(clusters: &[CephClusterListEntry]) -> Self {
        let mut counts = Self::default();
        // an admin decided to no longer track forgotten clusters
        for cluster in clusters
            .iter()
            .filter(|cluster| cluster.state != CephClusterState::Tombstoned)
        {
            match health_cell(cluster).0 {
                Status::Success => counts.ok += 1,
                Status::Warning => counts.warning += 1,
                Status::Error => counts.error += 1,
                Status::Unknown => counts.unknown += 1,
            }
            if cluster.muted_count.is_some_and(|muted| muted > 0) {
                counts.muted += 1;
            }
        }
        counts
    }
}

#[derive(Properties, PartialEq)]
struct CephPanel {
    counts: HealthCounts,
    /// Whether the user may audit remotes, which a cluster and the Ceph cluster list need.
    may_audit_remotes: bool,
}

impl From<CephPanel> for VNode {
    fn from(value: CephPanel) -> Self {
        VComp::new::<PdmCephPanel>(Rc::new(value), None).into()
    }
}

struct PdmCephPanel;

impl Component for PdmCephPanel {
    type Message = ();
    type Properties = CephPanel;

    fn create(_ctx: &Context<Self>) -> Self {
        Self
    }

    fn update(&mut self, ctx: &Context<Self>, _msg: Self::Message) -> bool {
        if let Some(nav) = ctx.link().navigator() {
            nav.push(&AnyRoute::new("/ceph"));
        }
        false
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let props = ctx.props();
        let counts = &props.counts;

        if *counts == HealthCounts::default() {
            // a view does not grant access to Ceph clusters, unlike to the other resources
            let text = if props.may_audit_remotes {
                tr!("No Ceph clusters available")
            } else {
                tr!("Ceph clusters are only shown with access to their remotes")
            };
            return empty_panel_message(text);
        }

        let rows = [
            (Status::Success, tr!("OK"), counts.ok),
            (Status::Warning, tr!("Warning"), counts.warning),
            (Status::Error, tr!("Error"), counts.error),
            (Status::Unknown, tr!("Unknown"), counts.unknown),
        ];
        let muted =
            (counts.muted > 0).then(|| (ceph_muted_icon(), tr!("With Muted Checks"), counts.muted));

        let tiles: Vec<ListTile> = rows
            .into_iter()
            .filter(|(status, _, count)| *status != Status::Unknown || *count > 0)
            .map(|(status, label, count)| (Fa::from(status), label, count))
            .chain(muted)
            .map(|(icon, label, count)| {
                let tile = ListTile::new()
                    .with_child(icon)
                    .with_child(Container::new().padding_x(2).with_child(label))
                    .with_child(Container::new().class(TextAlign::Right).with_child(count));
                if props.may_audit_remotes {
                    interactive_tile(tile, ctx.link().callback(|_| ()))
                } else {
                    tile
                }
            })
            .collect();

        tile_list(tiles, "auto auto 1fr").into()
    }
}

/// Create a panel with the number of Ceph clusters per health state.
///
/// With `may_audit_remotes`, the panel links to the Ceph cluster list.
pub fn create_ceph_panel(
    clusters: SharedState<LoadResult<Vec<CephClusterListEntry>, Error>>,
    may_audit_remotes: bool,
) -> Panel {
    let clusters = clusters.read();
    Panel::new()
        .title(create_title_with_icon("ceph", tr!("Ceph Clusters")))
        .with_optional_child(clusters.data.as_deref().map(|clusters| CephPanel {
            counts: clusters.into(),
            may_audit_remotes,
        }))
        .with_optional_child((!clusters.has_data()).then(loading_column))
        .with_optional_child(
            clusters
                .error
                .as_ref()
                .map(|err| error_message(&crate::error_text(err))),
        )
}
