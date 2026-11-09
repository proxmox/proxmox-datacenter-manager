use std::collections::HashSet;
use std::rc::Rc;

use proxmox_yew_comp::{Status, StatusRow};
use yew::Properties;

use proxmox_human_byte::HumanByte;
use pwt::{
    css::{AlignItems, FontStyle, TextAlign, WhiteSpace},
    prelude::*,
    props::WidgetBuilder,
    widget::{Column, Container, Fa, Panel, Row, error_message},
};
use pwt_macros::widget;

use pdm_api_types::resource::PveResource;

use crate::renderer::{render_usage, separator, status_row_right_icon};

#[widget(comp=RemotePanelComp, @element)]
#[derive(Clone, Debug, PartialEq, Properties)]
pub struct RemotePanel {
    remote: String,
    resources: Rc<Vec<PveResource>>,
    error: Option<String>,
}

impl RemotePanel {
    pub fn new(remote: String, resources: Rc<Vec<PveResource>>, error: Option<String>) -> Self {
        yew::props!(Self {
            remote,
            resources,
            error
        })
    }
}

pub struct RemotePanelComp {
    status: RemoteStatus,
}

#[derive(Default)]
struct RemoteStatus {
    guests: i32,
    guests_running: i32,
    templates: i32,
    guest_cores_running: f64,
    guest_cores: f64,
    guest_memory_running: u64,
    guest_memory: u64,
    max_cores: f64,
    memory: u64,
    max_memory: u64,
    storage: u64,
    max_storage: u64,
    nodes: i32,
    cpu_usage: Option<f64>,
    level: &'static str,
}

impl RemoteStatus {
    fn from_resources(resources: &[PveResource]) -> Self {
        let mut guests = 0;
        let mut guests_running = 0;
        let mut templates = 0;
        let mut guest_cores_running = 0.0;
        let mut guest_cores = 0.0;
        let mut guest_memory_running = 0;
        let mut guest_memory = 0;
        let mut max_cores = 0.0;
        let mut memory = 0;
        let mut max_memory = 0;
        let mut storage = 0;
        let mut max_storage = 0;
        let mut nodes = 0;
        let mut cpu_usage = 0.0;
        let mut level = None;
        let mut seen_shared_storages: HashSet<String> = HashSet::new();

        for res in resources {
            match res {
                // A shared storage is listed once per node, a local one is separate per node. Count
                // only available entries: those of nodes without current data have no usage.
                PveResource::Storage(store) if store.status == "available" => {
                    if !store.shared || seen_shared_storages.insert(store.storage.clone()) {
                        storage += store.disk;
                        max_storage += store.maxdisk;
                    }
                }
                // only running guests count as such, as on the datacenter summary of Proxmox VE and
                // the dashboard: neither a paused guest nor one of a node without current data
                PveResource::Qemu(qemu) if !qemu.template => {
                    guests += 1;
                    guest_cores += qemu.maxcpu;
                    guest_memory += qemu.maxmem;
                    if qemu.status == "running" {
                        guests_running += 1;
                        guest_cores_running += qemu.maxcpu;
                        guest_memory_running += qemu.maxmem;
                    }
                }
                PveResource::Lxc(lxc) if !lxc.template => {
                    guests += 1;
                    guest_cores += lxc.maxcpu;
                    guest_memory += lxc.maxmem;
                    if lxc.status == "running" {
                        guests_running += 1;
                        guest_cores_running += lxc.maxcpu;
                        guest_memory_running += lxc.maxmem;
                    }
                }
                PveResource::Node(node) => {
                    nodes += 1;
                    max_cores += node.maxcpu;
                    memory += node.mem;
                    max_memory += node.maxmem;
                    cpu_usage += node.cpu * node.maxcpu;

                    match (node.level.as_str(), level) {
                        (x, Some(y)) if x == y => {}
                        (x, Some(y)) if x != y => {
                            level = Some(""); // TODO: add separate state for all subscribed but mixed.
                        }
                        ("c" | "b" | "s" | "p", None) => level = Some(node.level.as_str()),
                        _ => level = Some(""),
                    }
                }
                // templates cannot run, so they are counted apart from the guests
                PveResource::Qemu(_) | PveResource::Lxc(_) => templates += 1,
                PveResource::Storage(_) | PveResource::Network(_) => {}
            }
        }
        // render, but this would be all better with some actual types...
        let level = match level {
            Some("c") => "Community",
            Some("b") => "Basic",
            Some("s") => "Standard",
            Some("p") => "Premium",
            _ => "",
        };

        // weighted by cores, like the PVE datacenter summary and the PDM dashboard
        let cpu_usage = (max_cores > 0.0).then(|| cpu_usage / max_cores);

        RemoteStatus {
            guests,
            guests_running,
            templates,
            guest_cores_running,
            guest_cores,
            guest_memory_running,
            guest_memory,
            max_cores,
            memory,
            max_memory,
            storage,
            max_storage,
            nodes,
            cpu_usage,
            level,
        }
    }
}

impl yew::Component for RemotePanelComp {
    type Message = ();

    type Properties = RemotePanel;

    fn create(_ctx: &yew::Context<Self>) -> Self {
        Self {
            status: Default::default(),
        }
    }

    fn changed(&mut self, ctx: &Context<Self>, old_props: &Self::Properties) -> bool {
        if ctx.props().resources != old_props.resources {
            self.status = RemoteStatus::from_resources(&ctx.props().resources);
        }
        true
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let status = &self.status;
        let content = match &ctx.props().error {
            Some(err) => Column::new().padding(4).with_child(error_message(err)),
            None => Column::new()
                .gap(2)
                .with_child(status_row_right_icon(
                    tr!("Subscription Level"),
                    if status.level.is_empty() {
                        Status::Error
                    } else {
                        Status::Success
                    },
                    status.level.to_string(),
                ))
                .with_child(status_row_right_icon(
                    tr! {"Nodes"},
                    "fa-building",
                    format!("{}", status.nodes),
                ))
                .with_child(status_row_right_icon(
                    tr! {"Guests"},
                    "fa-desktop",
                    tr!(
                        "{0} / {1} (running / total)",
                        status.guests_running,
                        status.guests
                    ),
                ))
                .with_optional_child((status.templates > 0).then(|| {
                    status_row_right_icon(
                        tr!("Templates"),
                        "fa-file-o",
                        status.templates.to_string(),
                    )
                }))
                .with_child(separator())
                .with_child(
                    Row::new()
                        .class(AlignItems::Baseline)
                        .class(FontStyle::TitleMedium)
                        .gap(2)
                        .with_child(Fa::new("bar-chart"))
                        .with_child(tr!("Usage")),
                )
                .with_child({
                    let text = match status.cpu_usage {
                        Some(usage) => format!("{:.2}%", usage * 100.0),
                        None => tr!("N/A"),
                    };
                    status_row_right_icon(tr! {"Host CPU usage (avg.)"}, "fa-cpu", text)
                        .value(status.cpu_usage.map(|usage| usage as f32))
                })
                .with_child({
                    let (usage, text) = render_usage(status.memory, status.max_memory);
                    status_row_right_icon(tr! {"Host Memory used"}, "fa-memory", text).value(usage)
                })
                .with_child({
                    let (usage, text) = render_usage(status.storage, status.max_storage);
                    status_row_right_icon(tr! {"Host Storage used"}, "fa-database", text)
                        .value(usage)
                })
                .with_child(separator())
                .with_child(
                    Row::new()
                        .class(AlignItems::Baseline)
                        .class(FontStyle::TitleMedium)
                        .gap(2)
                        .with_child(Fa::new("pie-chart"))
                        .with_child(tr!("Allocation")),
                )
                .with_child(
                    StatusRow::new(tr! {"CPU Cores assigned"})
                        .icon_right(true)
                        .icon_class("fa fa-cpu")
                        .status(
                            Container::new()
                                .with_child(tr!(
                                    "{0} running / {1} physical ({2} total configured)",
                                    status.guest_cores_running,
                                    status.max_cores,
                                    status.guest_cores,
                                ))
                                .class(WhiteSpace::Normal)
                                .class(TextAlign::Right),
                        ),
                )
                .with_child(
                    StatusRow::new(tr! {"Memory assigned"})
                        .icon_right(true)
                        .icon_class("fa fa-memory")
                        .status(
                            Container::new()
                                .with_child(tr!(
                                    "{0} running / {1} physical ({2} total configured)",
                                    HumanByte::from(status.guest_memory_running),
                                    HumanByte::from(status.max_memory),
                                    HumanByte::from(status.guest_memory),
                                ))
                                .class(WhiteSpace::Normal)
                                .class(TextAlign::Right),
                        ),
                ),
        };

        Panel::new()
            .with_std_props(&ctx.props().std_props)
            .with_child(content)
            .into()
    }
}

#[cfg(test)]
mod tests {
    use pdm_api_types::resource::{PveNodeResource, PveQemuResource, PveStorageResource};

    use super::*;

    fn storage(node: &str, name: &str, shared: bool, status: &str, disk: u64) -> PveResource {
        PveResource::Storage(PveStorageResource {
            disk,
            maxdisk: if status == "available" { 1000 } else { 0 },
            id: format!("remote/test/storage/{node}/{name}"),
            storage: name.into(),
            node: node.into(),
            status: status.into(),
            shared,
        })
    }

    fn node(name: &str, cpu: f64, maxcpu: f64) -> PveResource {
        PveResource::Node(PveNodeResource {
            cgroup_mode: 2,
            cpu,
            maxcpu,
            id: format!("remote/test/node/{name}"),
            maxmem: 0,
            mem: 0,
            node: name.into(),
            uptime: 0,
            status: "online".into(),
            level: String::new(),
            ha_state: None,
        })
    }

    fn qemu(vmid: u32, status: &str, template: bool) -> PveResource {
        PveResource::Qemu(PveQemuResource {
            cpu: 0.0,
            maxcpu: 2.0,
            disk: 0,
            maxdisk: 0,
            id: format!("remote/test/guest/{vmid}"),
            maxmem: 1024,
            mem: 0,
            name: format!("vm{vmid}"),
            node: "node1".into(),
            pool: String::new(),
            status: status.into(),
            tags: Vec::new(),
            template,
            uptime: 0,
            vmid,
        })
    }

    #[test]
    fn storages_are_counted_per_node_unless_shared() {
        let resources = [
            // an entry without current data first must not hide the shared storage
            storage("node1", "nfs", true, "unknown", 0),
            storage("node2", "nfs", true, "available", 300),
            storage("node3", "nfs", true, "available", 300),
            storage("node1", "local", false, "unknown", 0),
            storage("node2", "local", false, "available", 10),
            storage("node3", "local", false, "available", 20),
        ];
        let status = RemoteStatus::from_resources(&resources);
        assert_eq!(status.storage, 330);
        assert_eq!(status.max_storage, 3000);
    }

    #[test]
    fn cpu_usage_is_weighted_by_cores() {
        assert_eq!(RemoteStatus::from_resources(&[]).cpu_usage, None);

        let resources = [node("large", 0.25, 60.0), node("small", 1.0, 4.0)];
        let status = RemoteStatus::from_resources(&resources);
        assert_eq!(status.cpu_usage, Some(0.296875));
    }

    #[test]
    fn templates_are_not_counted_as_guests() {
        let resources = [
            qemu(100, "running", false),
            qemu(101, "stopped", false),
            qemu(900, "stopped", true),
        ];
        let status = RemoteStatus::from_resources(&resources);
        assert_eq!((status.guests, status.guests_running), (2, 1));
        assert_eq!(status.templates, 1);
        assert_eq!(status.guest_cores, 4.0);
        assert_eq!(status.guest_memory, 2048);
    }

    #[test]
    fn only_running_guests_count_as_running() {
        let resources = [
            qemu(100, "running", false),
            qemu(101, "paused", false),
            qemu(102, "unknown", false),
            qemu(103, "stopped", false),
        ];
        let status = RemoteStatus::from_resources(&resources);
        assert_eq!((status.guests, status.guests_running), (4, 1));
        assert_eq!(status.guest_cores_running, 2.0);
        assert_eq!(status.guest_memory_running, 1024);
    }
}
