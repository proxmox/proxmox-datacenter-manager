use anyhow::Error;
use pdm_api_types::remotes::RemoteType;
use pdm_api_types::resource::{
    PveLxcResource, PveNetworkResource, PveNodeResource, PveQemuResource, PveStorageResource,
    ResourceView, SdnStatus, SearchCategory,
};
use pdm_client::types::{
    LxcConfig, LxcConfigMp, LxcConfigRootfs, LxcConfigUnused, PveQmIde, QemuConfig, QemuConfigSata,
    QemuConfigScsi, QemuConfigUnused, QemuConfigVirtio, StorageContent,
};
use pdm_search::SearchTerm;
use proxmox_deb_version::Version;
use proxmox_schema::property_string::PropertyString;
use proxmox_yew_comp::{ConsoleType, GuestState, NodeState, StorageState, XTermJs};
use pwt::{
    AsyncAbortGuard,
    css::{AlignItems, ColorScheme, FlexFit, FlexWrap, JustifyContent, Opacity},
    prelude::*,
    state::PersistentState,
    widget::{Badge, Button, Column, Container, Fa, Row, SegmentedButton, Toolbar, Tooltip},
};
use serde::{Deserialize, Serialize};
use yew::virtual_dom::Key;

use super::{GuestInfo, GuestType, guest_status};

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
        row.add_child(render_guest_tag(tag));
    }
    row
}

/// Returns the first `limit` tags, skipping empty ones like [`render_guest_tags`], and the number
/// of the others.
fn limit_tags(tags: &[String], limit: usize) -> (Vec<&str>, usize) {
    let mut tags = tags
        .iter()
        .map(String::as_str)
        .filter(|tag| !tag.is_empty());
    let shown = tags.by_ref().take(limit).collect();
    (shown, tags.count())
}

/// How [`render_guest_tags_limited`] shows the number of the tags it leaves out.
#[derive(Clone, Copy, PartialEq)]
pub enum TagCount {
    /// A neutral chip next to the tags.
    Chip,
    /// Plain, subdued text, where room is scarce, as in a table cell.
    Text,
}

/// Returns the first `limit` tags in one line, followed by the number of the others, with all tags
/// in its tooltip. Where there is room for a few tags only, this keeps them readable, while
/// [`render_guest_tags`] shrinks every tag. A tag longer than `max_width` is cut there.
pub fn render_guest_tags_limited(
    tags: &[String],
    limit: usize,
    max_width: &str,
    count: TagCount,
) -> Html {
    let (shown, others) = limit_tags(tags, limit);
    if shown.is_empty() {
        return Html::default();
    }
    let others = (others > 0).then(|| {
        let element = match count {
            // painted from the scheme like a badge
            TagCount::Chip => Container::new()
                .class("pve-tag")
                .class(ColorScheme::NeutralAlt)
                .style("background-color", "var(--pwt-color-background)")
                .style("color", "var(--pwt-color)"),
            TagCount::Text => Container::new().class(Opacity::ThreeQuarters),
        };
        element
            .style("flex-shrink", "0")
            .style("white-space", "nowrap")
            .with_child(format!("+{others}"))
    });
    let row = Row::new()
        .class("pve-tags")
        .gap(if count == TagCount::Chip { 2 } else { 1 })
        .children(shown.into_iter().map(|tag| {
            render_guest_tag(tag)
                .style("max-width", max_width.to_string())
                .style("white-space", "nowrap")
                .into()
        }))
        .with_optional_child(others);
    Tooltip::new(row)
        .style("min-width", "0")
        .rich_tip(render_guest_tags(tags).class(FlexWrap::Wrap))
        .into()
}

/// Returns an element for a tag, colored by its name, to be used inside a `pve-tags` container
pub fn render_guest_tag(tag: &str) -> Container {
    let color = pdm_ui_shared::colors::text_to_rgb(tag).unwrap();
    let foreground = pdm_ui_shared::colors::get_best_contrast_color(&color);

    Container::new()
        .class("pve-tag")
        .style("background-color", color.as_css_rgb().to_string())
        .style("color", foreground.as_css_rgb().to_string())
        .with_child(tag)
}

/// Returns whether a resource of the Proxmox VE remote `remote` matches every term of a list
/// filter. A `category:value` term matches like in the resource search, any other term a part of
/// the name, VMID, type, status, node or a tag, and with `match_remote` of the remote name, all
/// ignoring case.
pub fn resource_matches_filter(
    resource: &ResourceView,
    remote: &str,
    match_remote: bool,
    terms: &[SearchTerm],
) -> bool {
    terms.iter().all(|term| {
        let category = term
            .category
            .as_deref()
            .and_then(|c| c.parse::<SearchCategory>().ok());
        if let Some(category) = category {
            return resource.matches_search(remote, RemoteType::Pve, category, &term.value);
        }
        let text = term.value.to_lowercase();
        let contains = |value: &str| value.to_lowercase().contains(&text);
        (match_remote && contains(remote))
            || contains(resource.name())
            || resource
                .vmid()
                .is_some_and(|vmid| vmid.to_string().contains(&text))
            || contains(resource.resource_type().as_str())
            || contains(resource.status())
            || resource.node().is_some_and(contains)
            || resource.tags().iter().any(|tag| contains(tag))
    })
}

/// Returns a badge for the config lock of a guest
pub fn render_guest_lock(lock: &str) -> Badge {
    Badge::new(lock.to_string())
        .icon("lock")
        .tip(tr!("Config locked ({0})", lock))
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

/// Why a console cannot be opened on `node`, or `None` if `may_open` holds and `node` runs at
/// least Proxmox VE 9.1. An unknown version counts as new enough so the console page can decide.
pub(crate) fn console_unavailable_reason(
    may_open: bool,
    pve_manager_version: Option<&Version>,
    node: &str,
) -> Option<String> {
    if !may_open {
        Some(tr!(
            "The console requires the {0} privilege.",
            "Sys.Console"
        ))
    } else if pve_manager_version.is_some_and(|version| version < &Version::new("9.1.0", None)) {
        Some(tr!(
            "The console requires Proxmox VE {0} or newer on node '{1}'.",
            "9.1",
            node
        ))
    } else {
        None
    }
}

/// Why the console of `guest` cannot be opened, or `None` if it is available. Templates have no
/// console; non-templates use [`console_unavailable_reason`].
pub(crate) fn guest_console_unavailable_reason(
    guest: &ResourceView,
    may_open: bool,
    pve_manager_version: Option<&Version>,
) -> Option<String> {
    if guest_status(guest).is_some_and(|(_, template)| template) {
        Some(tr!("Not possible for templates"))
    } else {
        console_unavailable_reason(
            may_open,
            pve_manager_version,
            guest.node().unwrap_or_default(),
        )
    }
}

/// Opens the console of `guest` on `node` of `remote` in its own browser window. Containers
/// always open xterm.js; virtual machines open noVNC when `novnc` is true and xterm.js otherwise.
pub(crate) fn open_guest_console(remote: &str, node: &str, guest: GuestInfo, novnc: bool) {
    let (console_type, use_vnc) = match guest.guest_type {
        GuestType::Qemu => (
            ConsoleType::RemotePveKVM(remote.to_string(), guest.vmid as u64),
            novnc,
        ),
        GuestType::Lxc => (
            ConsoleType::RemotePveLXC(remote.to_string(), guest.vmid as u64),
            false,
        ),
    };
    XTermJs::open_xterm_js_viewer(console_type, node, use_vnc);
}

/// Opens a login shell on `node` of `remote` in its own browser window.
pub(crate) fn open_node_shell(remote: &str, node: &str) {
    let console_type = ConsoleType::RemotePveLoginShell(remote.to_string());
    XTermJs::open_xterm_js_viewer(console_type, node, false);
}

/// Returns `console`, or why it cannot be shown if the user lacks `Sys.Console` or `node` runs a
/// version of Proxmox VE that is too old for it. An unknown version counts as new enough.
pub(crate) fn render_console(
    may_open: bool,
    pve_manager_version: Option<&Version>,
    node: &str,
    console: impl FnOnce() -> Html,
) -> Html {
    if let Some(reason) = console_unavailable_reason(may_open, pve_manager_version, node) {
        return Row::new()
            .class(FlexFit)
            .class(JustifyContent::Center)
            .class(AlignItems::Center)
            .with_child(reason)
            .into();
    }
    console()
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum QemuConsoleType {
    #[default]
    NoVnc,
    XtermJs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SerialSupport {
    Loading,
    Available,
    Unavailable,
    Unknown,
}

/// Resolves which QEMU console backend to mount and why `xterm.js` is disabled, if at all.
///
/// While the VM status is still loading, `noVNC` renders immediately so the default path adds no
/// delay, while a stored `xterm.js` preference waits so a VM without a serial port does not trigger
/// a doomed termproxy request. Status fetch errors fail open so transient failures never block
/// access.
fn resolve_qemu_console_type(
    preferred: QemuConsoleType,
    serial: SerialSupport,
) -> (Option<QemuConsoleType>, Option<String>) {
    match serial {
        SerialSupport::Unavailable => (
            Some(QemuConsoleType::NoVnc),
            Some(tr!("The VM has no configured serial port.")),
        ),
        SerialSupport::Loading => match preferred {
            QemuConsoleType::NoVnc => (Some(QemuConsoleType::NoVnc), None),
            QemuConsoleType::XtermJs => (None, None),
        },
        SerialSupport::Available | SerialSupport::Unknown => (Some(preferred), None),
    }
}

#[derive(Clone, PartialEq, Properties)]
pub(crate) struct InlineConsoleProps {
    pub console_type: ConsoleType,
    pub node: String,
    #[prop_or_default]
    pub vnc: bool,
}

fn console_iframe_key(prefix: &str, generation: u64) -> Key {
    Key::from(format!("{prefix}-{generation}"))
}

fn console_toolbar_actions(
    disabled: bool,
    on_reconnect: Callback<()>,
    on_pop_out: Callback<()>,
) -> (Button, Button) {
    let reconnect = Button::new(tr!("Reconnect"))
        .icon_class("fa fa-refresh")
        .disabled(disabled)
        .on_activate(move |_| on_reconnect.emit(()));
    let pop_out = Button::new(tr!("Open in New Window"))
        .icon_class("fa fa-external-link")
        .disabled(disabled)
        .on_activate(move |_| on_pop_out.emit(()));
    (reconnect, pop_out)
}

fn popped_out_placeholder(on_reconnect: Callback<()>) -> Html {
    Column::new()
        .class(FlexFit)
        .class(JustifyContent::Center)
        .class(AlignItems::Center)
        .gap(2)
        .with_child(tr!("Console opened in a new window."))
        .with_child(
            Button::new(tr!("Reconnect"))
                .icon_class("fa fa-refresh")
                .on_activate(move |_| on_reconnect.emit(())),
        )
        .into()
}

/// Inline terminal or VNC console with reconnect and pop-out toolbar actions.
#[function_component(InlineConsole)]
pub(crate) fn inline_console(props: &InlineConsoleProps) -> Html {
    let generation = use_state(|| 0u64);
    use_effect_with(
        (props.console_type.clone(), props.node.clone(), props.vnc),
        {
            let generation = generation.clone();
            move |_| {
                generation.set(0);
                || ()
            }
        },
    );

    let on_reconnect = {
        let generation = generation.clone();
        Callback::from(move |()| generation.set(*generation + 1))
    };
    let on_pop_out = {
        let console_type = props.console_type.clone();
        let node = props.node.clone();
        let vnc = props.vnc;
        Callback::from(move |()| XTermJs::open_xterm_js_viewer(console_type.clone(), &node, vnc))
    };
    let (reconnect, pop_out) = console_toolbar_actions(false, on_reconnect, on_pop_out);

    let mut console = XTermJs::new();
    console.set_vnc(props.vnc);
    console.set_node_name(props.node.clone());
    console.set_console_type(props.console_type.clone());
    console.key = Some(console_iframe_key("console", *generation));

    Column::new()
        .class(FlexFit)
        .with_child(
            Toolbar::new()
                .border_bottom(true)
                .with_flex_spacer()
                .with_child(reconnect)
                .with_child(pop_out),
        )
        .with_child(console)
        .into()
}

#[derive(Clone, PartialEq, Properties)]
pub(crate) struct QemuConsoleProps {
    pub remote: String,
    pub node: String,
    pub vmid: u32,
}

/// QEMU guest console with a toolbar toggle between noVNC (default) and xterm.js.
#[function_component(QemuConsole)]
pub(crate) fn qemu_console(props: &QemuConsoleProps) -> Html {
    const STORAGE_KEY: &str = "PveQemuConsoleType";
    let selected = use_state(|| *PersistentState::<QemuConsoleType>::new(STORAGE_KEY));
    let serial = use_state(|| SerialSupport::Loading);
    let generation = use_state(|| 0u64);
    let popped_out = use_state(|| false);

    use_effect_with((props.remote.clone(), props.node.clone(), props.vmid), {
        let serial = serial.clone();
        let generation = generation.clone();
        let popped_out = popped_out.clone();
        move |(remote, _node, vmid)| {
            serial.set(SerialSupport::Loading);
            generation.set(0);
            popped_out.set(false);
            let remote = remote.clone();
            let vmid = *vmid;
            let serial = serial.clone();
            let guard = AsyncAbortGuard::spawn(async move {
                let next = match crate::pdm_client()
                    .pve_qemu_status(&remote, None, vmid)
                    .await
                {
                    Ok(status) if status.serial == Some(true) => SerialSupport::Available,
                    Ok(_) => SerialSupport::Unavailable,
                    Err(_) => SerialSupport::Unknown,
                };
                serial.set(next);
            });
            move || drop(guard)
        }
    });

    let (active, xterm_disabled_reason) = resolve_qemu_console_type(*selected, *serial);

    let button = |ty: QemuConsoleType,
                  label: String,
                  icon: &'static str,
                  disabled_reason: Option<String>| {
        let pressed = active == Some(ty);
        let is_disabled = disabled_reason.is_some();
        let selected = selected.clone();
        let popped_out = popped_out.clone();
        let mut button = Button::new(label)
            .icon_class(icon)
            .class(pressed.then_some(ColorScheme::Primary))
            .pressed(pressed)
            .disabled(is_disabled)
            .attribute("aria-pressed", if pressed { "true" } else { "false" })
            .on_activate(move |_| {
                if !is_disabled {
                    popped_out.set(false);
                    PersistentState::<QemuConsoleType>::new(STORAGE_KEY).update(ty);
                    selected.set(ty);
                }
            });
        if let Some(reason) = disabled_reason {
            button = button.attribute("title", reason);
        }
        button
    };

    let switcher = SegmentedButton::new()
        .aria_label(tr!("Console type"))
        .with_button(button(
            QemuConsoleType::NoVnc,
            tr!("noVNC"),
            "fa fa-desktop",
            None,
        ))
        .with_button(button(
            QemuConsoleType::XtermJs,
            tr!("xterm.js"),
            "fa fa-terminal",
            xterm_disabled_reason,
        ));

    let on_reconnect = {
        let generation = generation.clone();
        let popped_out = popped_out.clone();
        Callback::from(move |()| {
            popped_out.set(false);
            generation.set(*generation + 1);
        })
    };
    let on_pop_out = {
        let remote = props.remote.clone();
        let node = props.node.clone();
        let vmid = props.vmid;
        let popped_out = popped_out.clone();
        Callback::from(move |()| {
            let Some(active_type) = active else {
                return;
            };
            let novnc = active_type == QemuConsoleType::NoVnc;
            XTermJs::open_xterm_js_viewer(
                ConsoleType::RemotePveKVM(remote.clone(), vmid as u64),
                &node,
                novnc,
            );
            // QEMU only allows one serial terminal client at a time, so unmount the inline
            // xterm.js session immediately when popping it out into its own window.
            if !novnc {
                popped_out.set(true);
            }
        })
    };
    let (reconnect, pop_out) =
        console_toolbar_actions(active.is_none(), on_reconnect.clone(), on_pop_out);

    let body: Html = match active {
        Some(_) if *popped_out => popped_out_placeholder(on_reconnect),
        Some(active_type) => {
            let novnc = active_type == QemuConsoleType::NoVnc;
            let mut console = XTermJs::new();
            console.set_vnc(novnc);
            console.set_node_name(props.node.clone());
            console.set_console_type(ConsoleType::RemotePveKVM(
                props.remote.clone(),
                props.vmid as u64,
            ));
            // Remount the iframe cleanly when switching backends so iframe navigation does not
            // pollute browser history.
            console.key = Some(console_iframe_key(
                if novnc { "novnc" } else { "xtermjs" },
                *generation,
            ));
            console.into()
        }
        None => Row::new()
            .class(FlexFit)
            .class(JustifyContent::Center)
            .class(AlignItems::Center)
            .with_child(Fa::new("").class("pwt-loading-icon"))
            .into(),
    };

    Column::new()
        .class(FlexFit)
        .with_child(
            Toolbar::new()
                .border_bottom(true)
                .with_child(switcher)
                .with_flex_spacer()
                .with_child(reconnect)
                .with_child(pop_out),
        )
        .with_child(body)
        .into()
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

#[cfg(test)]
mod tests {
    use pdm_api_types::resource::{AsResourceView, PveQemuResource, Resource};
    use pdm_search::SearchTerm;

    use super::{
        QemuConsoleType, SerialSupport, console_iframe_key, limit_tags, resolve_qemu_console_type,
        resource_matches_filter,
    };

    #[test]
    fn console_iframe_keys_change_with_mode_and_generation() {
        assert_ne!(
            console_iframe_key("novnc", 0),
            console_iframe_key("xtermjs", 0),
        );
        assert_ne!(
            console_iframe_key("xtermjs", 0),
            console_iframe_key("xtermjs", 1),
        );
        assert_eq!(
            console_iframe_key("console", 2),
            console_iframe_key("console", 2),
        );
    }

    #[test]
    fn qemu_console_serial_fallback() {
        assert_eq!(
            resolve_qemu_console_type(QemuConsoleType::NoVnc, SerialSupport::Loading),
            (Some(QemuConsoleType::NoVnc), None),
        );
        assert_eq!(
            resolve_qemu_console_type(QemuConsoleType::XtermJs, SerialSupport::Loading),
            (None, None),
        );
        assert_eq!(
            resolve_qemu_console_type(QemuConsoleType::XtermJs, SerialSupport::Available),
            (Some(QemuConsoleType::XtermJs), None),
        );
        let (mode, reason) =
            resolve_qemu_console_type(QemuConsoleType::XtermJs, SerialSupport::Unavailable);
        assert_eq!(mode, Some(QemuConsoleType::NoVnc));
        assert!(reason.is_some());

        let (mode, reason) =
            resolve_qemu_console_type(QemuConsoleType::NoVnc, SerialSupport::Unavailable);
        assert_eq!(mode, Some(QemuConsoleType::NoVnc));
        assert!(reason.is_some());

        assert_eq!(
            resolve_qemu_console_type(QemuConsoleType::XtermJs, SerialSupport::Unknown),
            (Some(QemuConsoleType::XtermJs), None),
        );
    }

    #[test]
    fn limited_tags() {
        let tags = |count: usize| -> Vec<String> { (0..count).map(|i| format!("t{i}")).collect() };

        assert_eq!(limit_tags(&tags(0), 1), (vec![], 0));
        assert_eq!(limit_tags(&tags(1), 1), (vec!["t0"], 0));
        assert_eq!(limit_tags(&tags(3), 1), (vec!["t0"], 2));
        assert_eq!(limit_tags(&tags(14), 2), (vec!["t0", "t1"], 12));

        let with_empty = vec![String::new(), "a".into(), String::new(), "b".into()];
        assert_eq!(limit_tags(&with_empty, 1), (vec!["a"], 1));
    }

    #[test]
    fn list_filter() {
        let guest = Resource::PveQemu(PveQemuResource {
            cpu: 0.0,
            maxcpu: 1.0,
            disk: 0,
            maxdisk: 0,
            ha_state: None,
            id: "remote/remote1/guest/100".into(),
            lock: None,
            maxmem: 0,
            mem: 0,
            name: "web01".into(),
            node: "node1".into(),
            pool: String::new(),
            status: "running".into(),
            tags: vec!["Prod".into()],
            template: false,
            uptime: 0,
            vmid: 100,
        });
        let matches = |input: &str, match_remote| {
            let terms: Vec<SearchTerm> = input.split_whitespace().map(SearchTerm::from).collect();
            resource_matches_filter(&guest.as_resource_view(), "remote1", match_remote, &terms)
        };

        assert!(matches("Status:running", false));
        assert!(matches("status:RUN WEB", false));
        assert!(!matches("status:running db", false));
        assert!(matches("prod node1 100 qemu", false));
        assert!(matches("unknown:running", false));
        assert!(!matches("remote1", false));
        assert!(matches("remote1", true));
    }
}
