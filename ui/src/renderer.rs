use proxmox_yew_comp::MeterLabel;
use pwt::css::{AlignItems, FlexFit, FlexWrap, FontStyle, JustifyContent, TextAlign, TextTruncate};
use pwt::prelude::*;
use pwt::props::ContainerBuilder;
use pwt::widget::{Badge, Column, Container, Fa, Panel, Row, Tooltip};

use proxmox_human_byte::HumanByte;

use pdm_api_types::remotes::RemoteType;
use pdm_api_types::resource::{AsResourceView, PveNodeHaState, ResourceView};

use crate::pve::utils::{TagCount, render_guest_lock, render_guest_tags_limited};
use crate::{pbs, pve};

/// The number of tags a tree row shows next to the name of a guest, the others are counted.
const TREE_TAGS: usize = 1;
/// The width at which the tag of a tree row is cut, about eight characters.
const TREE_TAG_MAX_WIDTH: &str = "calc(8ch + 2 * var(--pwt-spacer-2))";

pub fn render_resource_name(resource: impl AsResourceView, vmid_first: bool) -> String {
    match resource.as_resource_view() {
        ResourceView::PveStorage(storage) => storage.storage.clone(),
        ResourceView::PveQemu(qemu) => pve::utils::render_qemu_name(qemu, vmid_first),
        ResourceView::PveLxc(lxc) => pve::utils::render_lxc_name(lxc, vmid_first),
        ResourceView::PveNode(node) => node.node.clone(),
        ResourceView::PveNetwork(network) => network.name().to_string(),
        ResourceView::PbsNode(node) => node.name.clone(),
        ResourceView::PbsDatastore(store) => store.name.clone(),
    }
}

pub fn render_resource_extra_info(resource: impl AsResourceView) -> Option<Html> {
    match resource.as_resource_view() {
        ResourceView::PveNode(node) => match node.ha_state.as_ref()? {
            PveNodeHaState::Maintenance => Some(
                Badge::new(tr!("HA Maintenance"))
                    .color_scheme(pwt::css::ColorScheme::PrimaryContainer)
                    .icon("wrench")
                    .into(),
            ),
            _ => None,
        },
        guest @ (ResourceView::PveQemu(_) | ResourceView::PveLxc(_)) => {
            let lock: Option<Html> = guest.lock().map(|lock| render_guest_lock(lock).into());
            let tags = guest.tags();
            let tags: Option<Html> = (!tags.is_empty()).then(|| {
                // the tags give way first, so that the name stays readable
                Container::new()
                    .min_width(0)
                    .style("flex-shrink", "100000")
                    .with_child(render_guest_tags_limited(
                        tags,
                        TREE_TAGS,
                        TREE_TAG_MAX_WIDTH,
                        TagCount::Text,
                    ))
                    .into()
            });
            (lock.is_some() || tags.is_some()).then(|| html! {<>{lock}{tags}</>})
        }
        _ => None,
    }
}

/// The icon of a remote, which tells a Proxmox Backup Server, a standalone Proxmox VE node and a
/// Proxmox VE cluster apart.
pub fn remote_icon(ty: RemoteType, cluster: bool) -> &'static str {
    match ty {
        RemoteType::Pbs => "floppy-o",
        RemoteType::Pve if cluster => "server",
        RemoteType::Pve => "building",
    }
}

/// The short product name of a remote type, as shown in compact Type columns.
pub fn remote_type_short_name(ty: RemoteType) -> &'static str {
    match ty {
        RemoteType::Pve => "PVE",
        RemoteType::Pbs => "PBS",
    }
}

pub fn render_resource_icon(resource: impl AsResourceView) -> Fa {
    let class = match resource.as_resource_view() {
        ResourceView::PveStorage(_) => "database",
        ResourceView::PveQemu(_) => "desktop",
        ResourceView::PveLxc(_) => "cube",
        ResourceView::PveNode(_) => "building",
        ResourceView::PveNetwork(_) => "fa-sdn",
        ResourceView::PbsNode(_) => "building-o",
        ResourceView::PbsDatastore(_) => "floppy-o",
    };

    Fa::new(class)
}

pub fn render_status_icon(resource: impl AsResourceView) -> Container {
    match resource.as_resource_view() {
        ResourceView::PveStorage(store) => pve::utils::render_storage_status_icon(store),
        ResourceView::PveQemu(qemu) => pve::utils::render_qemu_status_icon(qemu),
        ResourceView::PveLxc(lxc) => pve::utils::render_lxc_status_icon(lxc),
        ResourceView::PveNode(node) => pve::utils::render_node_status_icon(node),
        ResourceView::PveNetwork(network) => pve::utils::render_sdn_status_icon(network),
        ResourceView::PbsNode(node) => pbs::render_node_status_icon(node),
        ResourceView::PbsDatastore(store) => {
            pbs::render_datastore_status_icon("floppy-o", Some(store.status()))
        }
    }
}

pub(crate) fn status_row_right_icon(
    title: String,
    icon: impl Into<Classes>,
    text: String,
) -> MeterLabel {
    status_row(title, icon, text).icon_right(true)
}

pub(crate) fn status_row(title: String, icon: impl Into<Classes>, text: String) -> MeterLabel {
    MeterLabel::with_zero_optimum(title)
        .icon_class(classes!(icon.into(), "fa", "fa-fw"))
        .low(0.8)
        .high(0.9)
        .animated(true)
        .status(text)
}

/// Returns the usage ratio and its text for a meter, or no ratio and "N/A" if the total is zero,
/// for example for an inactive storage or before the first load.
pub(crate) fn render_usage(used: u64, total: u64) -> (Option<f32>, String) {
    if total == 0 {
        return (None, tr!("N/A"));
    }
    let usage = used as f64 / total as f64;
    let text = tr!(
        "{0}% ({1} of {2})",
        format!("{:.2}", usage * 100.0),
        HumanByte::from(used),
        HumanByte::from(total),
    );
    (Some(usage as f32), text)
}

pub(crate) fn memory_status_row(used: u64, total: u64) -> MeterLabel {
    let (usage, text) = render_usage(used, total);
    status_row(tr!("Memory usage"), "fa-memory", text)
        .low(0.9)
        .high(0.975)
        .value(usage)
}

pub(crate) fn separator() -> Container {
    Container::new().with_child(html! {<hr />}).padding_y(2)
}

pub(crate) fn render_tree_column(icon: Html, text: impl Into<Html>) -> Row {
    Row::new()
        .min_width(0)
        .class(AlignItems::Center)
        .gap(2)
        .with_child(Row::new().style("flex-shrink", "0").with_child(icon))
        .with_child(
            Container::new()
                .with_child(text)
                .style("text-overflow", "ellipsis")
                .style("overflow", "hidden"),
        )
}

/// Splits `text` into what comes before `name`, `name` and what follows, finding `name` by the
/// `end` that follows it, so that a name that also occurs before it, like a guest called "VM" in
/// "VM 'VM (100)'", is found at the right place.
fn split_around_name<'a>(
    text: &'a str,
    name: &str,
    end: &str,
) -> Option<(&'a str, &'a str, &'a str)> {
    let start = text.find(&format!("{name}{end}"))?;
    let (head, rest) = text.split_at(start);
    let (name, tail) = rest.split_at(name.len());
    Some((head, name, tail))
}

/// Returns `text` on one line in which only `name`, followed by `end`, is cut with an ellipsis if
/// the text does not fit, so that what comes before and after it stays visible, for example the
/// type and the VMID around the name of a guest. The tooltip shows the whole text.
pub(crate) fn render_label_shrinking_name(text: String, name: &str, end: &str) -> Html {
    let Some((head, name, tail)) = split_around_name(&text, name, end) else {
        return Container::new().class(TextTruncate).with_child(text).into();
    };
    // `pre` keeps the spaces next to the name
    let kept = |part: &str| {
        Container::new()
            .style("flex-shrink", "0")
            .style("white-space", "pre")
            .with_child(part.to_string())
    };
    let row = Row::new()
        .min_width(0)
        .with_child(kept(head))
        .with_child(
            Container::new()
                .class(TextTruncate)
                .with_child(name.to_string()),
        )
        .with_child(kept(tail));
    Tooltip::new(row).style("min-width", "0").tip(text).into()
}

/// Returns the title of a resource panel, with optional extras like badges after the name.
///
/// The header also holds the panel tools, so in a narrow panel the extras move below the name,
/// and the name is truncated.
pub(crate) fn render_panel_title(icon: &str, name: impl Into<Html>, extra: Option<Html>) -> Html {
    Row::new()
        .class(FlexWrap::Wrap)
        .class(AlignItems::Center)
        .class("pwt-column-gap-2")
        .class("pwt-row-gap-1")
        .with_child(
            Row::new()
                .min_width(0)
                .class(AlignItems::Center)
                .gap(2)
                .with_child(Fa::new(icon))
                .with_child(Container::new().class(TextTruncate).with_child(name)),
        )
        .with_optional_child(extra.map(|extra| {
            Container::new()
                .min_width(0)
                .class(FontStyle::BodyMedium)
                .with_child(extra)
        }))
        .into()
}

/// Returns a panel header with `title` and `tools` in a wrapping row, an optional inline
/// `title_action` that stays next to the title without wrapping, and an optional `line` below
/// them across the whole width of the panel. In a narrow panel the tools wrap onto a row below
/// the title so that the guest name stays readable.
pub(crate) fn render_panel_header(
    title: Option<Html>,
    title_action: Option<Html>,
    tools: Vec<Html>,
    line: Option<Html>,
) -> Html {
    let has_header = title.is_some() || title_action.is_some() || !tools.is_empty();

    let mut header_row = Row::new()
        .attribute("role", "group")
        .attribute("aria-label", tr!("Panel header"))
        .class("pwt-panel-header")
        .class(FlexWrap::Wrap)
        .class(AlignItems::Center)
        .class("pwt-column-gap-2")
        .class("pwt-row-gap-1");
    if title.is_some() || title_action.is_some() {
        header_row.add_child(
            Row::new()
                .attribute("role", "none")
                .class("pwt-panel-header-text")
                .class(AlignItems::Center)
                .gap(2)
                .min_width(0)
                .style("flex", "1 1 20rem")
                .with_optional_child(
                    title.map(|title| Container::new().min_width(0).with_child(title)),
                )
                .with_optional_child(title_action.map(|action| {
                    Row::new()
                        .class(FontStyle::BodyMedium)
                        .class(AlignItems::Center)
                        .style("flex-shrink", "0")
                        .with_child(action)
                })),
        );
    }
    if !tools.is_empty() {
        header_row.add_child(
            Row::new()
                .class(AlignItems::Center)
                .class(FlexWrap::Wrap)
                .gap(1)
                .style("margin-left", "auto")
                .children(tools),
        );
    }

    Panel::new()
        .with_optional_child(has_header.then_some(header_row))
        .with_optional_child(line.map(|line| {
            Container::new()
                .class("pwt-panel-header")
                .style("padding-top", "0")
                .with_child(line)
        }))
        .into()
}

/// Returns a simple row with a title and an icon that can be used to separate sections.
pub(crate) fn render_title_row(title: String, icon: &str) -> Row {
    Row::new()
        .class(pwt::css::AlignItems::Baseline)
        .class(pwt::css::FontStyle::TitleMedium)
        .gap(2)
        .with_child(Fa::new(icon))
        .with_child(title)
}

/// The hint of an empty list of remotes: `add`, which tells to add one, or, as the list only has
/// the remotes the user may see, whom to ask for a user who may not add remotes.
pub(crate) fn no_remotes_hint(acl: &proxmox_yew_comp::AclContext, add: String) -> String {
    match acl.check_privs(&["resource"], pdm_api_types::PRIV_RESOURCE_MODIFY) {
        true => add,
        false => tr!(
            "Ask an administrator to add a remote or to grant you access to one, or log in as a user who may add remotes."
        ),
    }
}

/// A centered, large-icon empty state with a title and an optional explanatory hint.
pub(crate) fn empty_state(icon: &str, title: String, hint: impl Into<Option<String>>) -> Html {
    Column::new()
        .class(FlexFit)
        .class(JustifyContent::Center)
        .class(AlignItems::Center)
        .class(TextAlign::Center)
        .gap(2)
        .padding(4)
        .with_child(Fa::new(icon).large_3x())
        .with_child(
            Container::from_tag("span")
                .class(FontStyle::TitleMedium)
                .with_child(title),
        )
        .with_optional_child(hint.into().map(|hint| {
            Container::from_tag("span")
                .style("max-width", "60ch")
                .with_child(hint)
        }))
        .into()
}

/// One line per entry, for example for a rich tooltip or a dialog text. Strings that are direct
/// children of a flex container would run together into one line.
pub(crate) fn lines(lines: impl IntoIterator<Item = String>) -> Column {
    Column::new().children(
        lines
            .into_iter()
            .map(|line| Container::new().with_child(line).into()),
    )
}

#[cfg(test)]
mod tests {
    use super::split_around_name;

    #[test]
    fn name_in_label() {
        let split = |text| split_around_name(text, "web", " (100)");
        assert_eq!(split("VM 'web (100)'"), Some(("VM '", "web", " (100)'")));
        assert_eq!(split("web (100)"), Some(("", "web", " (100)")));
        assert_eq!(split("VM 100"), None);

        // the name also occurs before it
        assert_eq!(
            split_around_name("VM 'VM (100)'", "VM", " (100)"),
            Some(("VM '", "VM", " (100)'"))
        );
    }
}
