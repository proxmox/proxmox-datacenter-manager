use std::rc::Rc;

use anyhow::Error;
use yew::virtual_dom::{VComp, VNode};
use yew_router::AnyRoute;
use yew_router::prelude::RouterScopeExt;

use pwt::prelude::*;
use pwt::state::SharedState;
use pwt::widget::{ListTile, Panel, error_message};

use pdm_api_types::remote_updates::{RemoteUpdateStatus, UpdateSummary};

use crate::LoadResult;
use crate::dashboard::{
    create_title_with_icon, empty_panel_message, interactive_tile, loading_column, tile_list,
};
use crate::remotes::updates::{StatusIcon, count_remote_node_updates, render_status_icon};

/// Number of nodes and remotes by their update status.
#[derive(Clone, Default, PartialEq)]
struct UpdateCounts {
    up_to_date_nodes: u64,
    updatable_nodes: u64,
    failed_nodes: u64,
    failed_remotes: u64,
    unchecked_remotes: u64,
}

impl From<&UpdateSummary> for UpdateCounts {
    fn from(summary: &UpdateSummary) -> Self {
        let mut counts = Self::default();
        for remote in summary.remotes.values() {
            match remote.status {
                RemoteUpdateStatus::Success => {}
                RemoteUpdateStatus::Error => {
                    counts.failed_remotes += 1;
                    continue;
                }
                RemoteUpdateStatus::Unknown => {
                    counts.unchecked_remotes += 1;
                    continue;
                }
            }
            let node_counts = count_remote_node_updates(remote);
            counts.up_to_date_nodes += node_counts.up_to_date;
            counts.updatable_nodes += node_counts.updatable;
            counts.failed_nodes += node_counts.failed;
        }
        counts
    }
}

#[derive(Properties, PartialEq)]
struct UpdatesPanel {
    counts: UpdateCounts,
    /// Whether the rows open the update overview of the remotes.
    drill_down: bool,
}

impl From<UpdatesPanel> for VNode {
    fn from(value: UpdatesPanel) -> Self {
        VComp::new::<PdmUpdatesPanel>(Rc::new(value), None).into()
    }
}

struct PdmUpdatesPanel;

impl Component for PdmUpdatesPanel {
    type Message = ();
    type Properties = UpdatesPanel;

    fn create(_ctx: &Context<Self>) -> Self {
        Self
    }

    fn update(&mut self, ctx: &Context<Self>, _msg: Self::Message) -> bool {
        if let Some(nav) = ctx.link().navigator() {
            nav.push(&AnyRoute::new("/remotes/updates"));
        }
        false
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let props = ctx.props();
        let counts = &props.counts;

        // the same icons as in the update overview of the remotes
        let rows = [
            (
                counts.up_to_date_nodes,
                render_status_icon(StatusIcon::Ok),
                tr!("One node is up to date" | "{n} nodes are up to date" % counts.up_to_date_nodes),
            ),
            (
                counts.updatable_nodes,
                render_status_icon(StatusIcon::Updatable),
                tr!("One node has pending updates"
                    | "{n} nodes have pending updates" % counts.updatable_nodes),
            ),
            (
                counts.failed_nodes,
                render_status_icon(StatusIcon::Error),
                tr!("One node could not be checked"
                    | "{n} nodes could not be checked" % counts.failed_nodes),
            ),
            (
                counts.failed_remotes,
                render_status_icon(StatusIcon::Error),
                tr!("One remote could not be checked"
                    | "{n} remotes could not be checked" % counts.failed_remotes),
            ),
            (
                counts.unchecked_remotes,
                render_status_icon(StatusIcon::Unknown),
                tr!("One remote has not been checked yet"
                    | "{n} remotes have not been checked yet" % counts.unchecked_remotes),
            ),
        ];

        let tiles: Vec<ListTile> = rows
            .into_iter()
            .filter(|(count, _, _)| *count > 0)
            .map(|(_, icon, text)| {
                let tile = ListTile::new()
                    .with_child(icon.fixed_width())
                    .with_child(text);
                if props.drill_down {
                    interactive_tile(tile, ctx.link().callback(|_| ()))
                } else {
                    tile
                }
            })
            .collect();

        if tiles.is_empty() {
            return empty_panel_message(tr!("No nodes available"));
        }

        tile_list(tiles, "auto 1fr").into()
    }
}

/// Create a panel with the number of remote nodes that have pending updates.
///
/// With `drill_down`, the panel links to the update overview of the remotes.
pub fn create_updates_panel(
    summary: SharedState<LoadResult<UpdateSummary, Error>>,
    drill_down: bool,
) -> Panel {
    let summary = summary.read();
    Panel::new()
        .title(create_title_with_icon("refresh", tr!("Remote Updates")))
        .with_optional_child(summary.data.as_ref().map(|summary| UpdatesPanel {
            counts: summary.into(),
            drill_down,
        }))
        .with_optional_child((!summary.has_data()).then(loading_column))
        .with_optional_child(
            summary
                .error
                .as_ref()
                .map(|err| error_message(&crate::error_text(err))),
        )
}
