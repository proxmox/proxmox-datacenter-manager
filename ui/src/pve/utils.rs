use anyhow::Error;
use pdm_api_types::resource::{
    PveLxcResource, PveNetworkResource, PveNodeResource, PveQemuResource, PveStorageResource,
    SdnStatus,
};
use pdm_client::types::{
    LxcConfig, LxcConfigMp, LxcConfigRootfs, LxcConfigUnused, PveQmIde, QemuConfig, QemuConfigSata,
    QemuConfigScsi, QemuConfigUnused, QemuConfigVirtio, StorageContent,
};
use proxmox_deb_version::Version;
use proxmox_schema::property_string::PropertyString;
use proxmox_yew_comp::{GuestState, NodeState, StorageState};
use pwt::{
    css::{AlignItems, FlexFit, JustifyContent, Opacity},
    props::{ContainerBuilder, WidgetBuilder, WidgetStyleBuilder},
    tr,
    widget::{Container, Fa, Row},
};
use yew::Html;

/// Renders the display name for Virtual Machines, e.g. used for resource trees
pub fn render_qemu_name(qemu: &PveQemuResource, vmid_first: bool) -> String {
    render_guest_name(&qemu.name, qemu.vmid, vmid_first)
}

/// Renders the display name for Linux Containers, e.g. used for resource trees
pub fn render_lxc_name(lxc: &PveLxcResource, vmid_first: bool) -> String {
    render_guest_name(&lxc.name, lxc.vmid, vmid_first)
}

fn render_guest_name(name: &str, vmid: u32, vmid_first: bool) -> String {
    if vmid_first {
        format!("{vmid} ({name})")
    } else {
        format!("{name} ({vmid})")
    }
}

/// Renders the status icon for a Virtual Machine
pub fn render_lxc_status_icon(lxc: &PveLxcResource) -> Container {
    render_guest_status_icon("cube", &lxc.status, lxc.template)
}

/// Renders the status icon for a Virtual Machine
pub fn render_qemu_status_icon(qemu: &PveQemuResource) -> Container {
    render_guest_status_icon("desktop", &qemu.status, qemu.template)
}

fn render_guest_status_icon(base: &str, status: &str, template: bool) -> Container {
    let (status, extra_class) = match (status, template) {
        ("running", false) => (
            Some(
                Fa::from(GuestState::Running)
                    .fixed_width()
                    .class("status-icon"),
            ),
            None,
        ),
        ("stopped", false) => (None, Some(Opacity::Quarter)),
        ("paused", false) => (
            Some(
                Fa::from(GuestState::Paused)
                    .fixed_width()
                    .class("status-icon"),
            ),
            None,
        ),
        (_, true) => (Some(Fa::new(base).fixed_width().class("status-icon")), None),
        _ => (Some(GuestState::Unknown.into()), None),
    };
    Container::new()
        .class("pve-guest-icon")
        .with_child(
            Fa::new(if template { "file-o" } else { base })
                .fixed_width()
                .class(extra_class),
        )
        .with_optional_child(status)
}

/// Renders the status icon for a PveNode
pub fn render_node_status_icon(node: &PveNodeResource) -> Container {
    let extra = match node.status.as_str() {
        "online" => NodeState::Online,
        "offline" => NodeState::Offline,
        _ => NodeState::Unknown,
    };
    Container::new()
        .class("pdm-type-icon")
        .with_child(Fa::new("building").fixed_width())
        .with_child(Fa::from(extra).fixed_width().class("status-icon"))
}

/// Renders the status icon for a PveSdnZone
pub fn render_sdn_status_icon(network: &PveNetworkResource) -> Container {
    let (sdn_status, icon) = match network {
        PveNetworkResource::Zone(zone) => (zone.status(), "th"),
        PveNetworkResource::Fabric(fabric) => (fabric.status(), "road"),
    };

    let extra = match sdn_status {
        SdnStatus::Available => NodeState::Online,
        SdnStatus::Error => NodeState::Offline,
        _ => NodeState::Unknown,
    };

    Container::new()
        .class("pdm-type-icon")
        .with_child(Fa::new(icon).fixed_width())
        .with_child(Fa::from(extra).fixed_width().class("status-icon"))
}

/// Renders the status icon for a PveStorage
pub fn render_storage_status_icon(node: &PveStorageResource) -> Container {
    let extra = match node.status.as_str() {
        "available" => StorageState::Available,
        _ => StorageState::Unknown,
    };
    Container::new()
        .class("pdm-type-icon")
        .with_child(Fa::new("database").fixed_width())
        .with_child(Fa::from(extra).fixed_width().class("status-icon"))
}

/// Returns a [`pwt::widget::Row`] with an element for each tag
pub fn render_guest_tags(tags: &[String]) -> Row {
    let mut row = Row::new()
        .class("pve-tags")
        .gap(2)
        // use an absurdly high value to shrink the tags first
        .style("flex-shrink", "100000");

    for tag in tags {
        if tag.is_empty() {
            continue;
        }
        let color = pdm_ui_shared::colors::text_to_rgb(tag).unwrap();
        let foreground = pdm_ui_shared::colors::get_best_contrast_color(&color);

        row.add_child(
            Container::new()
                .class("pve-tag")
                .style("background-color", color.as_css_rgb().to_string())
                .style("color", foreground.as_css_rgb().to_string())
                .with_child(tag),
        );
    }
    row
}

/// Returns whether a guest in the given status is "live", that is up in some
/// form (running, paused, prelaunch or suspended) rather than stopped, so it
/// can be shut down but not started.
pub fn guest_is_live(status: &str) -> bool {
    matches!(status, "running" | "paused" | "prelaunch" | "suspended")
}

/// Translated, human-readable label for a guest status token.
pub fn guest_status_label(status: &str) -> String {
    match status {
        "running" => tr!("Running"),
        "stopped" => tr!("Stopped"),
        "paused" => tr!("Paused"),
        "suspended" => tr!("Suspended"),
        // unknown backend tokens can't be meaningfully translated; show verbatim
        other => other.to_string(),
    }
}

/// Returns `console`, or why it cannot be shown if `node` runs a version of Proxmox VE that is too
/// old for it. An unknown version counts as new enough.
pub(crate) fn render_console(
    pve_manager_version: Option<&Version>,
    node: &str,
    console: impl FnOnce() -> Html,
) -> Html {
    if pve_manager_version.is_some_and(|version| version < &Version::new("9.1.0", None)) {
        return Row::new()
            .class(FlexFit)
            .class(JustifyContent::Center)
            .class(AlignItems::Center)
            .with_child(tr!(
                "The console requires Proxmox VE {0} or newer on node '{1}'.",
                "9.1",
                node
            ))
            .into();
    }
    console()
}

/// Represents a drive of a QEMU guest
pub enum PveDriveQemu {
    Sata(QemuConfigSata),
    Scsi(QemuConfigScsi),
    Ide(PveQmIde),
    Virtio(QemuConfigVirtio),
    Unused(QemuConfigUnused),
}

impl PveDriveQemu {
    /// Returns the file of the drive, regardless of bus
    pub fn get_file(&self) -> &str {
        match self {
            PveDriveQemu::Sata(QemuConfigSata { file, .. })
            | PveDriveQemu::Scsi(QemuConfigScsi { file, .. })
            | PveDriveQemu::Ide(PveQmIde { file, .. })
            | PveDriveQemu::Virtio(QemuConfigVirtio { file, .. })
            | PveDriveQemu::Unused(QemuConfigUnused { file, .. }) => file,
        }
    }
}

// note: uses to_value so we can iterate over the keys
// unwrap is ok here, since we know that those are structs and strings
/// Iterates over every drive from the config
pub fn foreach_drive_qemu<F>(config: &QemuConfig, mut f: F)
where
    F: FnMut(&str, Result<PveDriveQemu, Error>),
{
    for (idx, value) in config.ide.iter() {
        let key = format!("ide{idx}");
        let res = value
            .parse::<PropertyString<PveQmIde>>()
            .map(|value| PveDriveQemu::Ide(value.into_inner()));
        f(&key, res.map_err(Error::from));
    }

    for (idx, value) in config.sata.iter() {
        let key = format!("sata{idx}");
        let res = value
            .parse::<PropertyString<QemuConfigSata>>()
            .map(|value| PveDriveQemu::Sata(value.into_inner()));
        f(&key, res.map_err(Error::from));
    }

    for (idx, value) in config.scsi.iter() {
        let key = format!("scsi{idx}");
        let res = value
            .parse::<PropertyString<QemuConfigScsi>>()
            .map(|value| PveDriveQemu::Scsi(value.into_inner()));
        f(&key, res.map_err(Error::from));
    }

    for (idx, value) in config.virtio.iter() {
        let key = format!("virtio{idx}");
        let res = value
            .parse::<PropertyString<QemuConfigVirtio>>()
            .map(|value| PveDriveQemu::Virtio(value.into_inner()));
        f(&key, res.map_err(Error::from));
    }

    for (idx, value) in config.unused.iter() {
        let key = format!("unused{idx}");
        let res = value
            .parse::<PropertyString<QemuConfigUnused>>()
            .map(|value| PveDriveQemu::Unused(value.into_inner()));
        f(&key, res.map_err(Error::from));
    }
}

/// Represents a drive from an LXC config
pub enum PveDriveLxc {
    RootFs(LxcConfigRootfs),
    Mp(LxcConfigMp),
    Unused(LxcConfigUnused),
}

impl PveDriveLxc {
    /// Returns the volume of the drive, regardless of type
    pub fn get_volume(&self) -> &str {
        match self {
            PveDriveLxc::RootFs(LxcConfigRootfs { volume, .. })
            | PveDriveLxc::Mp(LxcConfigMp { volume, .. })
            | PveDriveLxc::Unused(LxcConfigUnused { volume }) => volume,
        }
    }
}

/// Iterates over every drive from the config
pub fn foreach_drive_lxc<F>(config: &LxcConfig, mut f: F)
where
    F: FnMut(&str, Result<PveDriveLxc, Error>),
{
    if let Some(rootfs) = &config.rootfs {
        let key = "rootfs";
        let res = rootfs
            .parse::<PropertyString<LxcConfigRootfs>>()
            .map(|value| PveDriveLxc::RootFs(value.into_inner()));
        f(key, res.map_err(Error::from));
    }

    for (idx, value) in config.mp.iter() {
        let key = format!("mp{idx}");
        let res = value
            .parse::<PropertyString<LxcConfigMp>>()
            .map(|value| PveDriveLxc::Mp(value.into_inner()));
        f(&key, res.map_err(Error::from));
    }

    for (idx, value) in config.unused.iter() {
        let key = format!("unused{idx}");
        let res = value
            .parse::<PropertyString<LxcConfigUnused>>()
            .map(|value| PveDriveLxc::Unused(value.into_inner()));
        f(&key, res.map_err(Error::from));
    }
}

/// Renders the backend types of storages from PVE to a human understandable type
pub(crate) fn render_storage_type(ty: &str) -> String {
    if ty == "dir" {
        return tr!("Directory");
    }
    String::from(match ty {
        "lvm" => "LVM",
        "lvmthin" => "LVM-Thin",
        "btrfs" => "BTRFS",
        "nfs" => "NFS",
        "cifs" => "SMB/CIFS",
        "iscsi" => "iSCSI",
        "cephfs" => "CephFS",
        "pvecephfs" => "CephFS (PVE)",
        "rbd" => "RBD",
        "pveceph" => "RBD (PVE)",
        "zfs" => "ZFS over iSCSI",
        "zfspool" => "ZFS",
        "pbs" => "Proxmox Backup Server",
        "esxi" => "ESXi",
        _ => ty,
    })
}

/// Renders the backend content type of PVE into a human understandable type
pub(crate) fn render_content_type(ty: &StorageContent) -> String {
    match ty {
        StorageContent::Backup => tr!("Backup"),
        StorageContent::Images => tr!("Disk Image"),
        StorageContent::Import => tr!("Import"),
        StorageContent::Iso => tr!("ISO image"),
        StorageContent::Rootdir => tr!("Container"),
        StorageContent::Snippets => tr!("Snippets"),
        StorageContent::Vztmpl => tr!("Container template"),
        StorageContent::VmVol => tr!("VM Disk"),
        StorageContent::VmState => tr!("VM State"),
        StorageContent::CtVol => tr!("Container Volume"),
        StorageContent::None => tr!("None"),
        StorageContent::UnknownEnumValue(value) => tr!("unknown content type ({0})", value),
    }
}
