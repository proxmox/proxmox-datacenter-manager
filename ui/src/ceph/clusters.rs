//! `/ceph/clusters` - the datacenter-wide list of detected Ceph clusters.
//!
//! Each row shows the cluster's health, detection state, member count and a usage overview. The
//! list is keyed by fsid and not tied to a single PVE cluster, so it can also represent a
//! standalone Ceph cluster or a split stretch cluster, even if only partially.

use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use anyhow::Error;

use yew::virtual_dom::{Key, VComp, VNode};

use proxmox_human_byte::HumanByte;

use pwt::css::{AlignItems, FontColor};
use pwt::prelude::*;
use pwt::state::{NavigationContext, NavigationContextExt, Selection, Store};
use pwt::widget::data_table::{DataTable, DataTableColumn, DataTableHeader};
use pwt::widget::{Button, Container, Fa, Meter, Panel, Row};

use proxmox_yew_comp::{
    LoadableComponent, LoadableComponentContext, LoadableComponentMaster,
    LoadableComponentScopeExt, LoadableComponentState, Status,
};

use pdm_api_types::ceph::{CephClusterListEntry, CephClusterState};

use super::renderer::{
    ceph_cluster_state_label, ceph_health_label, ceph_health_severity, ceph_health_status,
};

/// Icon severity and label for the Health cell. A non-`Detected` cluster shows its detection state
/// (the health overlay is stale or unknown then), so the list keeps surfacing unreachable/gone
/// clusters without a separate column.
pub(crate) fn health_cell(item: &CephClusterListEntry) -> (Status, String) {
    match item.state {
        CephClusterState::Detected => (
            ceph_health_status(item.health.as_deref()),
            ceph_health_label(item.health.as_deref()),
        ),
        CephClusterState::Unreachable => (Status::Warning, ceph_cluster_state_label(item.state)),
        CephClusterState::Gone => (Status::Error, ceph_cluster_state_label(item.state)),
        CephClusterState::Tombstoned => (Status::Unknown, ceph_cluster_state_label(item.state)),
    }
}

/// Combined triage severity (higher is worse): a gone/unreachable cluster outranks any health
/// string, so it sorts to the top of the list.
fn row_severity(item: &CephClusterListEntry) -> u8 {
    match item.state {
        CephClusterState::Gone => 5,
        CephClusterState::Unreachable => 4,
        CephClusterState::Tombstoned => 1,
        CephClusterState::Detected => ceph_health_severity(item.health.as_deref()),
    }
}

/// Used/total capacity ratio for sorting; clusters without cached capacity sort as 0.
fn usage_ratio(item: &CephClusterListEntry) -> f64 {
    match (item.bytes_used, item.bytes_total) {
        (Some(used), Some(total)) if total > 0 => used as f64 / total as f64,
        _ => 0.0,
    }
}

/// A daemon "up / total" cell (OSDs up, monitors in quorum). Error-colored when fewer are up than
/// exist, since a down OSD or an out-of-quorum monitor is an availability risk that should stand
/// out; "-" when uncached.
fn daemon_cell(up: Option<i64>, total: Option<i64>) -> Html {
    match (up, total) {
        (Some(up), Some(total)) => {
            let text = format!("{up} / {total}");
            if up < total {
                Container::new()
                    .class(FontColor::Error)
                    .with_child(text)
                    .into()
            } else {
                html! { { text } }
            }
        }
        _ => html! { {"-"} },
    }
}

/// An OSD "{up} up, {in}/{total} in" cell. Red when any OSD is down (data availability risk), amber
/// when all are up but some are out (drained/rebalancing). The mixed phrasing keeps the two
/// independent dimensions (running vs. participating in data placement) readable as one cell.
fn osd_cell(up: Option<i64>, in_cluster: Option<i64>, total: Option<i64>) -> Html {
    match (up, in_cluster, total) {
        (Some(up), Some(in_cluster), Some(total)) => {
            let text = tr!("{0} up, {1}/{2} in", up, in_cluster, total);
            let color = if up < total {
                Some(FontColor::Error)
            } else if in_cluster < total {
                Some(FontColor::Warning)
            } else {
                None
            };
            match color {
                Some(color) => Container::new().class(color).with_child(text).into(),
                None => html! { { text } },
            }
        }
        _ => html! { {"-"} },
    }
}

/// The most significant ongoing activity for triage: storage pressure outranks reduced redundancy,
/// which outranks transient recovery; blank when idle.
fn activity_cell(item: &CephClusterListEntry) -> Html {
    let (label, color) = if item.nearfull == Some(true) {
        (tr!("Near full"), FontColor::Error)
    } else if item.degraded == Some(true) {
        (tr!("Degraded"), FontColor::Warning)
    } else if item.recovering == Some(true) {
        (tr!("Recovering"), FontColor::Warning)
    } else {
        return html! { {"-"} };
    };
    Container::new().class(color).with_child(label).into()
}

/// A usage cell: a threshold-colored fill bar plus the percentage.
fn usage_meter(used: i64, total: i64) -> Html {
    let ratio = if total > 0 {
        (used as f64 / total as f64) as f32
    } else {
        0.0
    };
    Row::new()
        .gap(2)
        .class(AlignItems::Center)
        // Let the meter grow to fill the cell; the percentage text keeps its content width, so the
        // bar takes whatever is left.
        .with_child(
            Container::new().style("flex", "1").with_child(
                Meter::new()
                    .low(0.7)
                    .high(0.85)
                    .optimum(0.0)
                    .value(ratio)
                    .animated(true)
                    .width("100%"),
            ),
        )
        .with_child(html! { { format!("{:.1}%", ratio * 100.0) } })
        .into()
}

async fn load_clusters() -> Result<Vec<CephClusterListEntry>, Error> {
    proxmox_yew_comp::http_get("/ceph/clusters", None).await
}

fn route_key(path: &str) -> Option<Key> {
    if path.is_empty() || path == "_" {
        None
    } else {
        Some(Key::from(path))
    }
}

fn route_matches_current(current: &str, route: &str) -> bool {
    if route.is_empty() {
        current.is_empty() || current == "_"
    } else {
        current == route
    }
}

#[derive(PartialEq, Properties)]
pub struct CephClusterListPanel {
    /// Invoked with the selected cluster, or `None` when the selection is cleared.
    #[prop_or_default]
    on_select: Option<Callback<Option<CephClusterListEntry>>>,
}

impl CephClusterListPanel {
    pub fn new() -> Self {
        yew::props!(Self {})
    }

    /// Set the callback fired when the selected cluster changes.
    pub fn on_select(mut self, cb: Callback<Option<CephClusterListEntry>>) -> Self {
        self.on_select = Some(cb);
        self
    }
}

pub enum Msg {
    Loaded(Vec<CephClusterListEntry>),
    KeySelected(Option<Key>),
    RouteChanged(String),
}

pub struct PdmCephClusterListPanel {
    state: LoadableComponentState<()>,
    selection: Selection,
    store: Store<CephClusterListEntry>,
    columns: Rc<Vec<DataTableHeader<CephClusterListEntry>>>,
    pending_key: Option<Key>,
    loaded: bool,
    _nav_handle: Option<ContextHandle<NavigationContext>>,
}

pwt::impl_deref_mut_property!(PdmCephClusterListPanel, state, LoadableComponentState<()>);

impl PdmCephClusterListPanel {
    fn emit_select(
        &self,
        ctx: &LoadableComponentContext<Self>,
        entry: Option<CephClusterListEntry>,
    ) {
        if let Some(cb) = &ctx.props().on_select {
            cb.emit(entry);
        }
    }
}

impl LoadableComponent for PdmCephClusterListPanel {
    type Message = Msg;
    type Properties = CephClusterListPanel;
    type ViewState = ();

    fn create(ctx: &LoadableComponentContext<Self>) -> Self {
        // The list overlays cached health and never fetches live
        ctx.link().repeated_load(10_000);
        let store =
            Store::with_extract_key(|item: &CephClusterListEntry| Key::from(item.cluster.clone()));

        // Single-click selection drives the master/detail split.
        let selection = Selection::new().on_select(
            ctx.link()
                .callback(|selection: Selection| Msg::KeySelected(selection.selected_key())),
        );

        let (nav_ctx, _nav_handle) = ctx
            .link()
            .context::<NavigationContext>(Callback::from({
                let link = ctx.link().clone();
                move |nav_ctx: NavigationContext| {
                    link.send_message(Msg::RouteChanged(nav_ctx.path()));
                }
            }))
            .unzip();
        let pending_key = nav_ctx.as_ref().and_then(|nav| route_key(&nav.path()));

        Self {
            state: LoadableComponentState::new(),
            selection,
            store,
            columns: columns(),
            pending_key,
            loaded: false,
            _nav_handle,
        }
    }

    fn load(
        &self,
        ctx: &LoadableComponentContext<Self>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>>>> {
        let link = ctx.link().clone();
        Box::pin(async move {
            let data = load_clusters().await.map_err(crate::shown_error)?;
            link.send_message(Msg::Loaded(data));
            Ok(())
        })
    }

    fn update(&mut self, ctx: &LoadableComponentContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::Loaded(data) => {
                self.store.write().set_data(data);
                if !self.loaded {
                    self.loaded = true;
                    let select_key = self
                        .pending_key
                        .take()
                        .or_else(|| self.selection.selected_key());
                    let entry = select_key
                        .as_ref()
                        .and_then(|key| self.store.read().lookup_record(key).cloned());
                    if let (Some(key), Some(entry)) = (select_key, entry) {
                        self.selection.select(key);
                        self.emit_select(ctx, Some(entry));
                    } else {
                        self.selection.clear();
                        self.emit_select(ctx, None);
                    }
                } else if let Some(key) = self.selection.selected_key() {
                    let entry = self.store.read().lookup_record(&key).cloned();
                    if let Some(entry) = entry {
                        self.emit_select(ctx, Some(entry));
                    } else {
                        self.selection.clear();
                        self.emit_select(ctx, None);
                    }
                }
                true
            }
            Msg::KeySelected(None) if !self.loaded => false,
            Msg::KeySelected(Some(key)) => {
                if !self.loaded {
                    self.pending_key = Some(key.clone());
                }
                let entry = self.store.read().lookup_record(&key).cloned();
                if let Some(entry) = entry {
                    if let Some(nav) = ctx.link().nav_context() {
                        if !route_matches_current(&nav.path(), &entry.cluster) {
                            ctx.link().push_relative_route(&entry.cluster);
                        }
                    }
                    self.emit_select(ctx, Some(entry));
                }
                true
            }
            Msg::KeySelected(None) => {
                self.emit_select(ctx, None);
                if let Some(nav) = ctx.link().nav_context() {
                    if !route_matches_current(&nav.path(), "") {
                        ctx.link().push_relative_route("");
                    }
                }
                true
            }
            Msg::RouteChanged(path) => {
                let key = route_key(&path);
                if self.loaded {
                    let found = key
                        .as_ref()
                        .is_some_and(|k| self.store.read().lookup_record(k).is_some());
                    if let (Some(key), true) = (key, found) {
                        if self.selection.selected_key().as_ref() != Some(&key) {
                            self.selection.select(key);
                        }
                    } else {
                        if !self.selection.is_empty() {
                            self.selection.clear();
                        }
                        self.emit_select(ctx, None);
                    }
                } else {
                    self.pending_key = key;
                }
                true
            }
        }
    }

    fn main_view(&self, ctx: &LoadableComponentContext<Self>) -> Html {
        let link = ctx.link().clone();
        let title = crate::renderer::render_panel_title("ceph", tr!("Ceph Clusters"), None);

        Panel::new()
            .class(pwt::css::FlexFit)
            .title(title)
            .with_tool(Button::refresh(self.loading()).onclick(move |_| link.send_reload()))
            .with_child(
                DataTable::new(Rc::clone(&self.columns), self.store.clone())
                    .class(pwt::css::FlexFit)
                    .selection(self.selection.clone()),
            )
            .into()
    }
}

impl From<CephClusterListPanel> for VNode {
    fn from(val: CephClusterListPanel) -> Self {
        VNode::from(
            VComp::new::<LoadableComponentMaster<PdmCephClusterListPanel>>(Rc::new(val), None),
        )
    }
}

fn columns() -> Rc<Vec<DataTableHeader<CephClusterListEntry>>> {
    Rc::new(vec![
        DataTableColumn::new(tr!("Health"))
            .width("minmax(130px,2fr)")
            .render(|item: &CephClusterListEntry| {
                let (status, label) = health_cell(item);
                // Fold the number of active health checks into the label rather than a separate
                // column that just restates the icon, the muted ones apart, as they do not count
                // for the health.
                let problems = item.problem_count.unwrap_or(0);
                let muted = item.muted_count.unwrap_or(0);
                let label = match (problems, muted) {
                    (0, 0) => label,
                    (_, 0) => tr!("{0} ({1})", label, problems),
                    (0, _) => tr!("{0} ({n} muted)" | "{0} ({n} muted)" % muted, label),
                    _ => tr!(
                        "{0} ({1}, {n} muted)" | "{0} ({1}, {n} muted)" % muted,
                        label,
                        problems
                    ),
                };
                Row::new()
                    .gap(2)
                    .class(AlignItems::Center)
                    .with_child(Fa::from(status))
                    .with_child(html! { { label } })
                    .into()
            })
            // Default-sort worst-first so problem clusters surface at the top.
            .sorter(|a: &CephClusterListEntry, b: &CephClusterListEntry| {
                row_severity(a).cmp(&row_severity(b))
            })
            .sort_order(false)
            .into(),
        DataTableColumn::new(tr!("Name"))
            .width("minmax(115px,3fr)")
            .get_property(|item: &CephClusterListEntry| &item.display_name)
            .into(),
        DataTableColumn::new(tr!("Remote"))
            .width("minmax(80px,2fr)")
            .render(|item: &CephClusterListEntry| {
                html! { { item.remote.clone().unwrap_or_default() } }
            })
            .into(),
        DataTableColumn::new(tr!("Capacity"))
            .width("minmax(90px,1fr)")
            .justify("right")
            .render(|item: &CephClusterListEntry| match item.bytes_total {
                Some(total) if total > 0 => {
                    html! { { format!("{:.1}", HumanByte::from(total.max(0) as u64)) } }
                }
                _ => html! { {"-"} },
            })
            .sorter(|a: &CephClusterListEntry, b: &CephClusterListEntry| {
                a.bytes_total.unwrap_or(0).cmp(&b.bytes_total.unwrap_or(0))
            })
            .into(),
        // follows from the capacity and the usage, hidden by default to leave room for the others
        DataTableColumn::new(tr!("Available"))
            .width("minmax(90px,1fr)")
            .hidden(true)
            .justify("right")
            .render(|item: &CephClusterListEntry| match item.bytes_avail {
                Some(avail) => html! { { format!("{:.1}", HumanByte::from(avail.max(0) as u64)) } },
                None => html! { {"-"} },
            })
            .sorter(|a: &CephClusterListEntry, b: &CephClusterListEntry| {
                a.bytes_avail.unwrap_or(0).cmp(&b.bytes_avail.unwrap_or(0))
            })
            .into(),
        DataTableColumn::new(tr!("Usage"))
            .width("minmax(110px,2fr)")
            .vertical_align("middle")
            .render(
                |item: &CephClusterListEntry| match (item.bytes_used, item.bytes_total) {
                    (Some(used), Some(total)) if total > 0 => usage_meter(used, total),
                    _ => html! { {"-"} },
                },
            )
            .sorter(|a: &CephClusterListEntry, b: &CephClusterListEntry| {
                usage_ratio(a).total_cmp(&usage_ratio(b))
            })
            .into(),
        DataTableColumn::new(tr!("OSDs"))
            .width("minmax(130px,2fr)")
            .justify("right")
            .render(|item: &CephClusterListEntry| {
                osd_cell(item.osds_up, item.osds_in, item.osds_total)
            })
            .sorter(|a: &CephClusterListEntry, b: &CephClusterListEntry| {
                a.osds_up.unwrap_or(0).cmp(&b.osds_up.unwrap_or(0))
            })
            .into(),
        DataTableColumn::new(tr!("Monitors"))
            .width("minmax(85px,1fr)")
            .justify("right")
            .render(|item: &CephClusterListEntry| daemon_cell(item.mons_in_quorum, item.mons_total))
            .sorter(|a: &CephClusterListEntry, b: &CephClusterListEntry| {
                a.mons_in_quorum
                    .unwrap_or(0)
                    .cmp(&b.mons_in_quorum.unwrap_or(0))
            })
            .into(),
        DataTableColumn::new(tr!("Activity"))
            .width("minmax(80px,2fr)")
            .render(activity_cell)
            .into(),
    ])
}

#[cfg(test)]
mod tests {
    use super::{Key, route_key, route_matches_current};

    #[test]
    fn route_key_maps_empty_placeholder_and_fsid() {
        assert_eq!(route_key(""), None);
        assert_eq!(route_key("_"), None);
        assert_eq!(
            route_key("4b4f7f8e-1234-5678-abcd-ef0123456789"),
            Some(Key::from("4b4f7f8e-1234-5678-abcd-ef0123456789"))
        );
    }

    #[test]
    fn route_matches_current_handles_empty_placeholder_and_fsid() {
        assert!(route_matches_current("", ""));
        assert!(route_matches_current("_", ""));
        assert!(!route_matches_current("4b4f7f8e", ""));
        assert!(route_matches_current("4b4f7f8e", "4b4f7f8e"));
        assert!(!route_matches_current("", "4b4f7f8e"));
        assert!(!route_matches_current("_", "4b4f7f8e"));
        assert!(!route_matches_current("other", "4b4f7f8e"));
    }
}
