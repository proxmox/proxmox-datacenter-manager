use pwt::css;
use pwt::prelude::*;
use pwt::widget::{Column, Fa, Row};

use crate::widget::status_column;

mod top_entities;
pub use top_entities::create_top_entities_panel;

mod ceph_panel;
pub use ceph_panel::create_ceph_panel;

mod subscription_info;
pub use subscription_info::create_subscription_panel;

mod subscriptions_list;
pub use subscriptions_list::SubscriptionsList;

mod remote_panel;
pub use remote_panel::create_remote_panel;

mod gauge_panel;
pub use gauge_panel::create_gauge_panel;

mod guest_panel;
pub use guest_panel::create_guest_panel;
pub(crate) use guest_panel::create_guest_search_term;

mod map;
pub use map::create_map_panel;

mod node_attention;
mod task_list;

mod node_status_panel;
use node_status_panel::create_node_panel;

mod sdn_zone_panel;
pub use sdn_zone_panel::create_sdn_panel;

mod status_row;
pub use status_row::DashboardStatusRow;

mod filtered_tasks;

mod pbs_datastores_panel;
pub use pbs_datastores_panel::create_pbs_datastores_panel;
pub(crate) use pbs_datastores_panel::create_pbs_datastores_status_search_term;

mod tasks;
pub use tasks::create_task_summary_panel;

mod updates_panel;
pub use updates_panel::create_updates_panel;

pub mod view;

mod refresh_config_edit;
pub use refresh_config_edit::create_refresh_config_edit_window;

mod resource_tree;
pub use resource_tree::create_resource_tree;

fn loading_column() -> Column {
    Column::new()
        .padding(4)
        .class(css::FlexFit)
        .class(css::JustifyContent::Center)
        .class(css::AlignItems::Center)
        .with_child(html! {<i class={"pwt-loading-icon"} />})
}

/// Create a consistent title component for the given title and icon
fn create_title_with_icon(icon: &str, title: String) -> Html {
    Row::new()
        .class(css::AlignItems::Center)
        .gap(2)
        .with_child(Fa::new(icon))
        .with_child(title)
        .into()
}

use pwt::css::TextAlign;
use pwt::widget::{Container, List, ListTile};

/// Make a dashboard list tile interactive with click and Enter/Space keyboard activation.
pub(super) fn interactive_tile(tile: ListTile, on_activate: Callback<()>) -> ListTile {
    let activate_key = on_activate.clone();
    tile.tabindex(0)
        .interactive(true)
        .onclick(move |_| on_activate.emit(()))
        .onkeydown(move |event: KeyboardEvent| {
            if matches!(event.key().as_str(), "Enter" | " ") {
                // Space would scroll the dashboard as well
                event.prevent_default();
                activate_key.emit(());
            }
        })
}

/// Build an interactive dashboard status counter tile with icon, label, count, and search icon.
pub(super) fn count_tile(
    icon: Fa,
    label: impl Into<Html>,
    count: u64,
    on_activate: Callback<()>,
) -> ListTile {
    interactive_tile(
        ListTile::new()
            .with_child(icon)
            .with_child(Container::new().padding_x(2).with_child(label.into()))
            .with_child(
                Container::new()
                    .class(TextAlign::Right)
                    // FIXME: replace with `column_gap` to `List` when implemented
                    .padding_end(2)
                    .with_child(count),
            )
            .with_child(Fa::new("search")),
        on_activate,
    )
}

/// Render tiles inside a dashboard panel list with the given CSS grid column template.
pub(super) fn tile_list(tiles: Vec<ListTile>, grid_template_columns: &'static str) -> List {
    List::new(tiles.len() as u64, move |idx: u64| {
        tiles[idx as usize].clone()
    })
    .padding(4)
    .class(css::Flex::Fill)
    .grid_template_columns(grid_template_columns)
}

/// Render an empty-panel informational message row with a fixed-width info icon.
pub(super) fn empty_panel_message(text: String) -> Html {
    Row::new()
        .padding(4)
        .gap(2)
        .with_child(Fa::new("info-circle").fixed_width())
        .with_child(text)
        .into()
}
