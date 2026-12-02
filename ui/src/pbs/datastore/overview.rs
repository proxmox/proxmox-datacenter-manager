use std::rc::Rc;

use gloo_timers::callback::Timeout;
use pbs_api_types::{DataStoreConfig, DataStoreMountStatus, Operation};
use yew::{
    Properties,
    virtual_dom::{VComp, VNode},
};

use proxmox_human_byte::HumanByte;
use proxmox_yew_comp::utils::{format_duration_human, render_epoch};
use proxmox_yew_comp::{
    RRDGraph, RRDTimeframe, RRDTimeframeSelector, Series, StatusRow, rrd_value_renderer,
};
use pwt::{
    AsyncAbortGuard,
    css::{ColorScheme, FlexFit, FontColor, JustifyContent},
    prelude::*,
    props::WidgetBuilder,
    widget::{Column, Container, Progress, Row, error_message},
};

use pdm_api_types::resource::{PbsDatastoreGcSummary, PbsDatastoreResource, PbsDatastoreStatus};
use pdm_api_types::rrddata::PbsDatastoreDataPoint;

use crate::pbs::maintenance_type_text;
use crate::renderer::{render_usage, separator, status_row};

#[derive(Clone, PartialEq, Properties)]
pub struct DataStoreOverview {
    remote: String,
    config: DataStoreConfig,
    /// The resource of the datastore, which carries its status.
    status: Option<PbsDatastoreResource>,

    #[prop_or(60_000)]
    /// The interval for refreshing the rrd data
    pub rrd_interval: u32,

    #[prop_or(10_000)]
    /// The interval for refreshing the status data
    pub status_interval: u32,
}

impl Eq for DataStoreOverview {}

impl DataStoreOverview {
    pub fn new(
        remote: String,
        config: DataStoreConfig,
        status: Option<PbsDatastoreResource>,
    ) -> Self {
        yew::props!(Self {
            remote,
            config,
            status
        })
    }
}

impl From<DataStoreOverview> for VNode {
    fn from(val: DataStoreOverview) -> Self {
        VComp::new::<DataStoreOverviewComp>(Rc::new(val), None).into()
    }
}

pub enum Msg {
    ReloadRrd,
    RrdResult(Result<Vec<PbsDatastoreDataPoint>, proxmox_client::Error>),
    UpdateRrdTimeframe(RRDTimeframe),
}

pub struct DataStoreOverviewComp {
    loaded: bool,
    last_rrd_error: Option<proxmox_client::Error>,
    _status_timeout: Option<Timeout>,
    // replaced by every graph load, which aborts a load for a previous timeframe
    rrd_load_guard: Option<AsyncAbortGuard>,

    rrd_time_frame: RRDTimeframe,

    time: Rc<Vec<i64>>,
    disk: Rc<Series>,
    disk_max: Rc<Series>,
    disk_read: Rc<Series>,
    disk_write: Rc<Series>,
}

impl DataStoreOverviewComp {
    async fn reload_rrd(
        remote: &str,
        id: &str,
        rrd_time_frame: RRDTimeframe,
    ) -> Result<Vec<PbsDatastoreDataPoint>, proxmox_client::Error> {
        let rrd = crate::pdm_client()
            .pbs_datastore_rrddata(remote, id, rrd_time_frame.mode, rrd_time_frame.timeframe)
            .await?;
        Ok(rrd)
    }
}

impl yew::Component for DataStoreOverviewComp {
    type Message = Msg;

    type Properties = DataStoreOverview;

    fn create(ctx: &yew::Context<Self>) -> Self {
        ctx.link().send_message(Msg::ReloadRrd);
        Self {
            loaded: false,
            rrd_load_guard: None,
            _status_timeout: None,
            last_rrd_error: None,

            rrd_time_frame: RRDTimeframe::load(),

            time: Rc::new(Vec::new()),
            disk: Rc::new(Series::new("", Vec::new())),
            disk_max: Rc::new(Series::new("", Vec::new())),
            disk_read: Rc::new(Series::new("", Vec::new())),
            disk_write: Rc::new(Series::new("", Vec::new())),
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        let link = ctx.link().clone();
        let props = ctx.props();
        let remote = props.remote.clone();
        let id = props.config.name.clone();
        match msg {
            Msg::ReloadRrd => {
                let timeframe = self.rrd_time_frame;
                self.rrd_load_guard = Some(AsyncAbortGuard::spawn(async move {
                    let res = Self::reload_rrd(&remote, &id, timeframe).await;
                    link.send_message(Msg::RrdResult(res));
                }));
                false
            }
            Msg::RrdResult(res) => {
                match res {
                    Ok(rrd) => {
                        self.last_rrd_error = None;

                        let mut disk = Vec::new();
                        let mut disk_max = Vec::new();
                        let mut disk_read = Vec::new();
                        let mut disk_write = Vec::new();
                        let mut time = Vec::new();
                        for data in rrd {
                            disk.push(data.disk_used.unwrap_or(f64::NAN));
                            disk_max.push(data.disk_total.unwrap_or(f64::NAN));
                            disk_read.push(data.disk_read.unwrap_or(f64::NAN));
                            disk_write.push(data.disk_write.unwrap_or(f64::NAN));
                            time.push(data.time as i64);
                        }

                        self.disk = Rc::new(Series::new(tr!("Usage"), disk));
                        self.disk_max = Rc::new(Series::new(tr!("Total"), disk_max));
                        self.disk_read = Rc::new(Series::new(tr!("Disk Read"), disk_read));
                        self.disk_write = Rc::new(Series::new(tr!("Disk Write"), disk_write));
                        self.time = Rc::new(time);
                    }
                    Err(err) => self.last_rrd_error = Some(err),
                }
                self._status_timeout = Some(Timeout::new(props.rrd_interval, move || {
                    link.send_message(Msg::ReloadRrd)
                }));
                self.loaded = true;
                true
            }
            Msg::UpdateRrdTimeframe(rrd_time_frame) => {
                self.rrd_time_frame = rrd_time_frame;
                ctx.link().send_message(Msg::ReloadRrd);
                false
            }
        }
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();

        Container::new()
            .class(FlexFit)
            .class(ColorScheme::Neutral)
            .with_child(
                // FIXME: add some 'visible' or 'active' property to the progress
                Progress::new()
                    .value((self.loaded).then_some(0.0))
                    .style("opacity", (self.loaded).then_some("0")),
            )
            .with_child(
                Column::new()
                    .gap(2)
                    .padding(4)
                    .with_child(
                        StatusRow::new(tr!("Path"))
                            .icon_class("fa fa-fw fa-folder-o")
                            .status(&props.config.path),
                    )
                    .with_optional_child(props.config.comment.as_deref().map(|comment| {
                        StatusRow::new(tr!("Comment"))
                            .icon_class("fa fa-fw fa-comment-o")
                            .status(comment)
                    }))
                    .with_optional_child(props.config.get_maintenance_mode().map(|mode| {
                        StatusRow::new(tr!("Maintenance Mode"))
                            .icon_class("fa fa-fw fa-wrench")
                            .status(match mode.message {
                                Some(msg) if !msg.is_empty() => {
                                    format!("{} (\"{msg}\")", maintenance_type_text(mode.ty))
                                }
                                _ => maintenance_type_text(mode.ty),
                            })
                    }))
                    .with_optional_child(props.status.as_ref().and_then(render_mount_status)),
            )
            .with_optional_child(
                props
                    .status
                    .as_ref()
                    .map(|store| render_health(store, &props.config)),
            )
            .with_child(separator().padding_x(4))
            .with_optional_child(
                self.last_rrd_error
                    .as_ref()
                    .map(|err| error_message(&crate::error_text(err))),
            )
            .with_child(
                Row::new()
                    .padding_x(4)
                    .padding_y(1)
                    .class(JustifyContent::FlexEnd)
                    .with_child(
                        RRDTimeframeSelector::new()
                            .on_change(ctx.link().callback(Msg::UpdateRrdTimeframe)),
                    ),
            )
            .with_child(
                Container::new().class(FlexFit).with_child(
                    Column::new()
                        .padding(4)
                        .gap(4)
                        .with_child(
                            RRDGraph::new(self.time.clone())
                                .title(tr!("Usage"))
                                .render_value(rrd_value_renderer::render_bytes)
                                .serie0(Some(self.disk.clone()))
                                .serie1(Some(self.disk_max.clone())),
                        )
                        .with_child(
                            RRDGraph::new(self.time.clone())
                                .title(tr!("Disk I/O"))
                                .binary(true)
                                .render_value(rrd_value_renderer::render_bandwidth)
                                .serie0(Some(self.disk_read.clone()))
                                .serie1(Some(self.disk_write.clone())),
                        ),
                ),
            )
            .into()
    }
}

fn render_mount_status(store: &PbsDatastoreResource) -> Option<StatusRow> {
    let status = match store.mount_status? {
        DataStoreMountStatus::Mounted => tr!("Mounted"),
        DataStoreMountStatus::NotMounted => tr!("Not mounted"),
        _ => return None,
    };
    Some(
        StatusRow::new(tr!("Mount Status"))
            .icon_class("fa fa-fw fa-plug")
            .status(status),
    )
}

/// Renders the error, usage and garbage collection status of a datastore, as far as they are
/// known.
fn render_health(store: &PbsDatastoreResource, config: &DataStoreConfig) -> Column {
    let mut column = Column::new().gap(2).padding_x(4).padding_bottom(4);

    // A maintenance mode that allows reading does not cause an error, so it is a real one.
    let readable = config
        .get_maintenance_mode()
        .is_some_and(|mode| mode.check(Operation::Read).is_ok());
    if store.status() == PbsDatastoreStatus::Error || readable {
        if let Some(error) = &store.error {
            column.add_child(error_message(error));
        }
    }

    let total = store.usable_space();
    if total > 0 {
        let (usage, text) = render_usage(store.disk, total);
        column.add_child(status_row(tr!("Usage"), "fa-hdd-o", text).value(usage));
        // the usage of an S3 backend is the one of its local cache, which does not grow steadily
        if store.backend_type.as_deref() != Some("s3") {
            column.add_child(
                StatusRow::new(tr!("Estimated Full"))
                    .icon_class("fa fa-fw fa-line-chart")
                    .status(render_estimated_full(store, proxmox_time::epoch_i64())),
            );
        }
    }

    if let Some(gc_summary) = &store.gc_summary {
        render_gc_summary(&mut column, gc_summary);
    }

    column
}

fn render_estimated_full(store: &PbsDatastoreResource, now: i64) -> String {
    if store.avail == Some(0) {
        return tr!("Full");
    }
    let Some(full_date) = store.estimated_full_date else {
        return tr!("Not enough data");
    };
    let remaining = full_date.saturating_sub(now);
    if remaining <= 0 {
        tr!("Never")
    } else {
        tr!("in {0}", format_duration_human(remaining as f64))
    }
}

/// Adds the summary of the last completed garbage collection, like the Proxmox Backup Server
/// shows it.
fn render_gc_summary(column: &mut Column, gc_summary: &PbsDatastoreGcSummary) {
    column.add_child(
        StatusRow::new(tr!("Last Completed Garbage Collection"))
            .icon_class("fa fa-fw fa-trash-o")
            .status(match gc_summary.last_run {
                Some(last_run) => render_epoch(last_run),
                None => tr!("Never"),
            }),
    );
    if gc_summary.last_run.is_none() {
        return;
    }

    column.add_child(
        StatusRow::new(tr!("Removed Data"))
            .icon_class("fa fa-fw fa-trash")
            .status(HumanByte::from(gc_summary.removed_bytes).to_string()),
    );
    column.add_child(
        StatusRow::new(tr!("Pending Data"))
            .icon_class("fa fa-fw fa-hourglass-half")
            .status(HumanByte::from(gc_summary.pending_bytes).to_string()),
    );
    column.add_child(
        StatusRow::new(tr!("Deduplication Factor"))
            .icon_class("fa fa-fw fa-compress")
            .status(format!("{:.2}", gc_summary.deduplication_factor)),
    );
    if gc_summary.bad_chunks > 0 {
        column.add_child(
            StatusRow::new(tr!("Bad Chunks"))
                .icon_class(classes!(
                    "fa",
                    "fa-fw",
                    "fa-exclamation-triangle",
                    FontColor::Error
                ))
                .status(gc_summary.bad_chunks.to_string()),
        );
    }
}

#[cfg(test)]
mod tests {
    use pdm_api_types::resource::PbsDatastoreResource;

    use super::render_estimated_full;

    #[test]
    fn full_datastore() {
        let now = 1_800_000_000;
        // an ext4 file system that reserves 5 of 100 blocks, with a flat usage
        let full = PbsDatastoreResource {
            maxdisk: 100,
            disk: 95,
            avail: Some(0),
            estimated_full_date: Some(0),
            ..Default::default()
        };
        assert_eq!(full.usable_space(), 95);
        assert_eq!(render_estimated_full(&full, now), "Full");

        let growing = PbsDatastoreResource {
            avail: Some(5),
            estimated_full_date: Some(now + 3600),
            ..full.clone()
        };
        assert_eq!(growing.usable_space(), 100);
        assert!(render_estimated_full(&growing, now).starts_with("in "));

        let flat = PbsDatastoreResource {
            avail: Some(5),
            ..full.clone()
        };
        assert_eq!(render_estimated_full(&flat, now), "Never");

        let far_past = PbsDatastoreResource {
            estimated_full_date: Some(i64::MIN),
            ..flat
        };
        assert_eq!(render_estimated_full(&far_past, now), "Never");

        // as cached by older versions
        let cached = PbsDatastoreResource {
            avail: None,
            estimated_full_date: None,
            ..full
        };
        assert_eq!(cached.usable_space(), 100);
        assert_eq!(render_estimated_full(&cached, now), "Not enough data");
    }
}
