use anyhow::Error;

use proxmox_human_byte::HumanByte;
use pwt::css;
use pwt::prelude::*;
use pwt::state::SharedState;
use pwt::widget::Fa;
use pwt::widget::{Container, Row, error_message};
use pwt::widget::{Panel, charts::PieChart};

use pdm_api_types::remotes::RemoteType;
use pdm_api_types::{resource::ResourcesStatus, views::NodeResourceType};

use crate::LoadResult;
use crate::dashboard::loading_column;

struct PanelConfig {
    show_cpu: bool,
    show_mem: bool,
    show_storage: bool,
    subtitle: bool,
}

impl PanelConfig {
    fn new(resource_type: Option<NodeResourceType>) -> Self {
        match resource_type {
            Some(NodeResourceType::Cpu) => PanelConfig {
                show_cpu: true,
                show_mem: false,
                show_storage: false,
                subtitle: false,
            },
            Some(NodeResourceType::Memory) => PanelConfig {
                show_cpu: false,
                show_mem: true,
                show_storage: false,
                subtitle: false,
            },
            Some(NodeResourceType::Storage) => PanelConfig {
                show_cpu: false,
                show_mem: false,
                show_storage: true,
                subtitle: false,
            },
            None => PanelConfig {
                show_cpu: true,
                show_mem: true,
                show_storage: true,
                subtitle: true,
            },
        }
    }
}

fn allocated_cores_text(cores: f64) -> String {
    if cores.fract() == 0.0 {
        tr!("{n} core allocated" | "{n} cores allocated" % cores as u64)
    } else if cores < 0.1 {
        tr!("<0.1 cores allocated")
    } else {
        tr!("{0} cores allocated", format!("{cores:.1}"))
    }
}

/// Creates a new gauge chart panel. Setting `resource_type` to `None` means we
/// create one gauge chart for each type in one panel.
///
/// Using `None` as remote_type means the resources from PVE and PBS will be combined.
pub fn create_gauge_panel(
    resource_type: Option<NodeResourceType>,
    remote_type: Option<RemoteType>,
    status: SharedState<LoadResult<ResourcesStatus, Error>>,
) -> Panel {
    let status = status.read();
    let conf = PanelConfig::new(resource_type);

    let is_loading = !status.has_data();

    Panel::new()
        .border(true)
        .with_optional_child(status.data.as_ref().map(|data| {
            let (cpu, mem, storage) = match remote_type {
                Some(RemoteType::Pve) => (
                    conf.show_cpu
                        .then_some((data.pve_cpu_stats.used, data.pve_cpu_stats.max)),
                    conf.show_mem
                        .then_some((data.pve_memory_stats.used, data.pve_memory_stats.total)),
                    conf.show_storage
                        .then_some((data.pve_storage_stats.used, data.pve_storage_stats.total)),
                ),
                Some(RemoteType::Pbs) => (
                    conf.show_cpu
                        .then_some((data.pbs_cpu_stats.used, data.pbs_cpu_stats.max)),
                    conf.show_mem
                        .then_some((data.pbs_memory_stats.used, data.pbs_memory_stats.total)),
                    conf.show_storage
                        .then_some((data.pbs_storage_stats.used, data.pbs_storage_stats.total)),
                ),
                None => (
                    conf.show_cpu.then_some((
                        data.pve_cpu_stats.used + data.pbs_cpu_stats.used,
                        data.pve_cpu_stats.max + data.pbs_cpu_stats.max,
                    )),
                    conf.show_mem.then_some((
                        data.pve_memory_stats.used + data.pbs_memory_stats.used,
                        data.pve_memory_stats.total + data.pbs_memory_stats.total,
                    )),
                    conf.show_storage.then_some((
                        data.pve_storage_stats.used + data.pbs_storage_stats.used,
                        data.pve_storage_stats.total + data.pbs_storage_stats.total,
                    )),
                ),
            };

            let chart = |percentage: Option<f64>, icon: Fa, title: String, value: Html| {
                let graphic: Html = match percentage {
                    Some(pct) => PieChart::gauge(title.clone(), pct)
                        .class(css::Overflow::Auto)
                        .text(format!("{:.0}%", pct * 100.))
                        .angle_start(75.0)
                        .angle_end(285.0)
                        .show_tooltip(false)
                        .into(),
                    None => Container::new()
                        .class(css::AlignSelf::Center)
                        .padding_bottom(2)
                        .with_child(icon.clone().large_4x())
                        .into(),
                };
                let subtitle = (conf.subtitle || percentage.is_none()).then(|| {
                    Row::new()
                        .gap(1)
                        .class(css::AlignItems::Center)
                        .class(css::JustifyContent::Center)
                        .with_optional_child(percentage.map(|_| icon))
                        .with_child(title)
                });
                html! {<>
                    {graphic}
                    {for subtitle.map(Html::from)}
                    {Container::new().class("pwt-font-body-medium").padding_top(1).with_child(value)}
                </>}
            };

            let byte_chart = |(used, total): (u64, u64), icon, title| {
                if total == 0 {
                    chart(None, icon, title, tr!("Unavailable").into())
                } else {
                    chart(
                        Some(used as f64 / total as f64),
                        icon,
                        title,
                        tr!("{0} of {1}", HumanByte::from(used), HumanByte::from(total)).into(),
                    )
                }
            };

            Container::new()
                .class("pdm-gauge-grid")
                .class(css::TextAlign::Center)
                .padding_y(4)
                .padding_x(2)
                .with_optional_child(cpu.map(|(used, total)| {
                    if total == 0.0 {
                        let text = match data.pve_cpu_stats.allocated {
                            Some(cores) if remote_type != Some(RemoteType::Pbs) && cores > 0.0 => {
                                html! {
                                    <span title={tr!("CPU cores allocated to running guests")}>
                                        {allocated_cores_text(cores)}
                                    </span>
                                }
                            }
                            _ => tr!("Unavailable").into(),
                        };
                        return chart(None, Fa::new("cpu"), tr!("CPU"), text);
                    }
                    let extra_text = match remote_type {
                        Some(RemoteType::Pve) => {
                            tr!(
                                "{0} of {1} cores ({2} allocated)",
                                format!("{used:.2}"),
                                format!("{total:.0}"),
                                format!("{:.0}", data.pve_cpu_stats.allocated.unwrap_or(0.0)),
                            )
                        }
                        _ => {
                            tr!(
                                "{0} of {1} cores",
                                format!("{used:.2}"),
                                format!("{total:.0}")
                            )
                        }
                    };
                    chart(
                        Some(used / total),
                        Fa::new("cpu"),
                        tr!("CPU"),
                        extra_text.into(),
                    )
                }))
                .with_optional_child(
                    mem.map(|usage| byte_chart(usage, Fa::new("memory"), tr!("Memory"))),
                )
                .with_optional_child(
                    storage.map(|usage| byte_chart(usage, Fa::new("database"), tr!("Storage"))),
                )
        }))
        .with_optional_child(is_loading.then_some(loading_column()))
        .with_optional_child(
            status
                .error
                .as_ref()
                .map(|err| error_message(&crate::error_text(err))),
        )
}

#[cfg(test)]
mod tests {
    use super::allocated_cores_text;

    #[test]
    fn allocated_core_labels() {
        assert_eq!(allocated_cores_text(1.0), "1 core allocated");
        assert_eq!(allocated_cores_text(2.0), "2 cores allocated");
        assert_eq!(allocated_cores_text(1.25), "1.2 cores allocated");
        assert_eq!(allocated_cores_text(0.2), "0.2 cores allocated");
        assert_eq!(allocated_cores_text(0.01), "<0.1 cores allocated");
    }
}
