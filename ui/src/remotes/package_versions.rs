//! Installed package versions of the nodes of a remote, as of the last update refresh.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::pin::Pin;
use std::rc::Rc;

use anyhow::Error;
use futures::Future;
use yew::virtual_dom::{Key, VComp, VNode};
use yew::{Html, Properties};

use pwt::css::{AlignItems, FlexFit, FontColor, FontStyle};
use pwt::prelude::*;
use pwt::props::ExtractPrimaryKey;
use pwt::state::Store;
use pwt::widget::data_table::{DataTable, DataTableColumn, DataTableHeader};
use pwt::widget::form::Checkbox;
use pwt::widget::{Button, Column, Container, Fa, Row, Toolbar, Tooltip};

use proxmox_yew_comp::utils::{copy_text_to_clipboard, render_epoch};
use proxmox_yew_comp::{
    LoadableComponent, LoadableComponentContext, LoadableComponentMaster,
    LoadableComponentScopeExt, LoadableComponentState,
};

use pdm_api_types::remote_updates::{NodePackage, NodePackageVersions, PackageState};
use pdm_api_types::remotes::RemoteType;

use crate::{compare_package_versions, pdm_client};

/// Package versions of the nodes of a remote, either of a single node or compared between all.
#[derive(Clone, PartialEq, Properties)]
pub struct PackageVersions {
    /// The remote to show the package versions of.
    pub remote: String,

    /// The type of the remote.
    pub remote_type: RemoteType,

    /// Show only this node, instead of comparing all nodes of the remote.
    #[prop_or_default]
    pub node: Option<String>,

    /// Nodes reported by the update summary, including those without cached package data.
    #[prop_or_default]
    pub expected_nodes: Vec<String>,
}

impl PackageVersions {
    pub fn new(remote: impl Into<String>, remote_type: RemoteType) -> Self {
        yew::props!(Self {
            remote: remote.into(),
            remote_type,
        })
    }

    pub fn expected_nodes(mut self, nodes: Vec<String>) -> Self {
        self.expected_nodes = nodes;
        self
    }

    pub fn node(mut self, node: impl Into<String>) -> Self {
        self.node = Some(node.into());
        self
    }
}

impl From<PackageVersions> for VNode {
    fn from(value: PackageVersions) -> Self {
        // All nodes of a remote are loaded at once, so only a different remote needs a new load.
        let key = Key::from(value.remote.as_str());
        let comp =
            VComp::new::<LoadableComponentMaster<PackageVersionsComp>>(Rc::new(value), Some(key));
        VNode::from(comp)
    }
}

/// The packages which carry the running kernel and the running API server version, in the
/// output of `pveversion -v` and `proxmox-backup-manager versions --verbose`.
fn running_info_packages(remote_type: RemoteType) -> (&'static str, &'static str) {
    match remote_type {
        RemoteType::Pve => ("proxmox-ve", "pve-manager"),
        RemoteType::Pbs => ("proxmox-backup", "proxmox-backup-server"),
    }
}

/// The kernel release of a kernel image package, for example `6.17.2-1-pve` for
/// `proxmox-kernel-6.17.2-1-pve-signed`.
///
/// Returns `None` for other packages, including the meta packages like `proxmox-kernel-6.17`.
fn kernel_release(package: &str) -> Option<&str> {
    let release = package
        .strip_prefix("proxmox-kernel-")
        .or_else(|| package.strip_prefix("pve-kernel-"))?;
    let release = release.strip_suffix("-signed").unwrap_or(release);

    (release.starts_with(|c: char| c.is_ascii_digit()) && release.ends_with("-pve"))
        .then_some(release)
}

/// The newest installed kernel, if it is newer than the running one.
///
/// Kernels are compared by their package version, so this stays silent if the running kernel is
/// not one of the installed kernel packages.
fn newer_installed_kernel(node: &NodePackageVersions) -> Option<&str> {
    let running = node.running_kernel.as_deref()?;

    let mut running_version = None;
    let mut newest: Option<(&str, &str)> = None;
    for package in &node.versions {
        let Some(release) = kernel_release(&package.package) else {
            continue;
        };
        if package.state != PackageState::Installed {
            continue;
        }
        let Some(version) = package.version.as_deref() else {
            continue;
        };
        if release == running {
            running_version = Some(version);
        }
        if newest.is_none_or(|(_, current)| {
            compare_package_versions(version, current) == Ordering::Greater
        }) {
            newest = Some((release, version));
        }
    }

    let (newest_release, newest_version) = newest?;
    let running_version = running_version?;
    (compare_package_versions(newest_version, running_version) == Ordering::Greater)
        .then_some(newest_release)
}

#[derive(Clone, PartialEq)]
enum CellValue {
    Version(String),
    State(PackageState),
    Missing,
}

#[derive(Clone, PartialEq)]
struct VersionCell {
    text: String,
    /// Untranslated comparison value, separate from the visible installation state.
    value: CellValue,
    warning: Option<String>,
}

impl VersionCell {
    fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            value: CellValue::Version(text.clone()),
            text,
            warning: None,
        }
    }

    fn package(package: Option<&NodePackage>) -> Self {
        let (text, value) = match package {
            Some(package) => match package.state {
                PackageState::Installed => {
                    return Self::new(package.version.clone().unwrap_or_default());
                }
                PackageState::NotCorrectlyInstalled => (
                    tr!("not correctly installed"),
                    CellValue::State(package.state),
                ),
                PackageState::ResidualConfig => {
                    (tr!("residual config"), CellValue::State(package.state))
                }
            },
            None => (tr!("not installed"), CellValue::Missing),
        };
        Self {
            text,
            value,
            warning: None,
        }
    }
}

#[derive(Clone, PartialEq)]
struct VersionRow {
    key: Key,
    label: String,
    /// Rows about the running system rather than a package.
    info: bool,
    /// Whether the nodes differ in this row.
    differs: bool,
    cells: Vec<VersionCell>,
}

impl ExtractPrimaryKey for VersionRow {
    fn extract_key(&self) -> Key {
        self.key.clone()
    }
}

impl VersionRow {
    fn info(key: &str, label: String, cells: Vec<VersionCell>) -> Self {
        Self {
            key: Key::from(format!("info/{key}")),
            label,
            info: true,
            differs: false,
            cells,
        }
    }

    /// Compare versions and installation states without feeding translated text to the version
    /// comparator. Highlight versions which are older than the newest installed one.
    fn compare_cells(mut self) -> Self {
        let Some(first) = self.cells.first() else {
            return self;
        };
        self.differs = self.cells.iter().any(|cell| cell.value != first.value);
        if !self.differs {
            return self;
        }

        let newest = self
            .cells
            .iter()
            .filter_map(|cell| match &cell.value {
                CellValue::Version(version) => Some(version.as_str()),
                _ => None,
            })
            .filter(|text| !text.is_empty())
            .max_by(|a, b| compare_package_versions(a, b))
            .map(str::to_owned);

        if let Some(newest) = newest {
            for cell in &mut self.cells {
                let CellValue::Version(version) = &cell.value else {
                    continue;
                };
                if cell.warning.is_none()
                    && !version.is_empty()
                    && compare_package_versions(version, &newest) == Ordering::Less
                {
                    cell.warning = Some(tr!("Other nodes have version {0}.", newest));
                }
            }
        }

        self
    }
}

/// Rows about the running system, with one cell per node.
fn info_rows(nodes: &[&NodePackageVersions]) -> Vec<VersionRow> {
    vec![
        VersionRow::info(
            "last-refresh",
            tr!("Last refresh"),
            nodes
                .iter()
                .map(|node| VersionCell::new(render_epoch(node.last_refresh)))
                .collect(),
        ),
        VersionRow::info(
            "running-kernel",
            tr!("Running kernel"),
            nodes
                .iter()
                .map(|node| VersionCell {
                    warning: newer_installed_kernel(node)
                        .map(|newer| tr!("Kernel {0} is installed, but not running yet.", newer)),
                    ..VersionCell::new(node.running_kernel.clone().unwrap_or_default())
                })
                .collect(),
        )
        .compare_cells(),
        // Not compared, the running version of PVE includes a commit hash.
        VersionRow::info(
            "running-version",
            tr!("Running API server version"),
            nodes
                .iter()
                .map(|node| VersionCell::new(node.running_version.clone().unwrap_or_default()))
                .collect(),
        ),
    ]
}

/// One row per package, with one cell per node.
///
/// When comparing nodes, kernel image packages are left out, as nodes keep different old kernels
/// around, and the running kernel row covers what matters.
fn package_rows(nodes: &[&NodePackageVersions], compare: bool) -> Vec<VersionRow> {
    let mut rows = Vec::new();

    // Keep the order of the remote, which lists the most important packages first.
    let mut seen = HashSet::new();
    let mut packages = Vec::new();
    for node in nodes {
        for package in &node.versions {
            if compare && kernel_release(&package.package).is_some() {
                continue;
            }
            if seen.insert(package.package.as_str()) {
                packages.push(package.package.as_str());
            }
        }
    }

    for package in packages {
        let cells = nodes
            .iter()
            .map(|node| VersionCell::package(node.versions.iter().find(|v| v.package == package)))
            .collect();

        rows.push(
            VersionRow {
                key: Key::from(format!("package/{package}")),
                label: package.to_string(),
                info: false,
                differs: false,
                cells,
            }
            .compare_cells(),
        );
    }

    rows
}

/// Text in the format of `pveversion -v`, which is what support asks for.
fn versions_as_text(node: &NodePackageVersions, remote_type: RemoteType) -> String {
    let (kernel_package, api_package) = running_info_packages(remote_type);

    let mut text = String::new();
    for package in &node.versions {
        let version = match package.state {
            PackageState::Installed => package.version.as_deref().unwrap_or_default(),
            PackageState::NotCorrectlyInstalled => "not correctly installed",
            PackageState::ResidualConfig => "residual config",
        };
        text.push_str(&format!("{}: {}", package.package, version));
        if package.package == kernel_package {
            if let Some(kernel) = &node.running_kernel {
                text.push_str(&format!(" (running kernel: {kernel})"));
            }
        } else if package.package == api_package {
            if let Some(version) = &node.running_version {
                text.push_str(&format!(" (running version: {version})"));
            }
        }
        text.push('\n');
    }
    text
}

fn render_cell(cell: &VersionCell) -> Html {
    match &cell.warning {
        Some(warning) => Tooltip::new(
            Row::new()
                .class(FontColor::Warning)
                .class(AlignItems::Baseline)
                .gap(2)
                .with_child(&cell.text)
                .with_child(Fa::new("exclamation-triangle")),
        )
        .tip(warning.clone())
        .into(),
        None if !matches!(cell.value, CellValue::Version(_)) => Container::new()
            .class(FontColor::Warning)
            .with_child(&cell.text)
            .into(),
        None => cell.text.clone().into(),
    }
}

enum Msg {
    LoadFinished(Vec<NodePackageVersions>),
    ShowAll(bool),
}

struct PackageVersionsComp {
    state: LoadableComponentState<()>,
    nodes: Vec<NodePackageVersions>,
    show_all: bool,
}

pwt::impl_deref_mut_property!(PackageVersionsComp, state, LoadableComponentState<()>);

impl PackageVersionsComp {
    fn shown_nodes(&self, props: &PackageVersions) -> Vec<&NodePackageVersions> {
        match &props.node {
            Some(name) => self
                .nodes
                .iter()
                .filter(|node| &node.node == name)
                .collect(),
            None => self.nodes.iter().collect(),
        }
    }

    fn columns(
        nodes: &[&NodePackageVersions],
        compare: bool,
    ) -> Rc<Vec<DataTableHeader<VersionRow>>> {
        let mut columns = vec![
            DataTableColumn::new(tr!("Package"))
                .width("minmax(200px, 2fr)")
                .render(|row: &VersionRow| {
                    if row.info {
                        Container::new()
                            .class(FontStyle::TitleSmall)
                            .with_child(&row.label)
                            .into()
                    } else {
                        row.label.clone().into()
                    }
                })
                .into(),
        ];

        for (index, node) in nodes.iter().enumerate() {
            let title = if compare {
                node.node.clone()
            } else {
                tr!("Version")
            };
            columns.push(
                DataTableColumn::new(title)
                    .width("minmax(130px, 1fr)")
                    .render(move |row: &VersionRow| match row.cells.get(index) {
                        Some(cell) => render_cell(cell),
                        None => Html::default(),
                    })
                    .into(),
            );
        }

        Rc::new(columns)
    }
}

impl LoadableComponent for PackageVersionsComp {
    type Properties = PackageVersions;
    type Message = Msg;
    type ViewState = ();

    fn create(ctx: &LoadableComponentContext<Self>) -> Self {
        // The versions change with the update status, which is refreshed in the background.
        ctx.link().repeated_load(10_000);

        Self {
            state: LoadableComponentState::new(),
            nodes: Vec::new(),
            show_all: false,
        }
    }

    fn load(
        &self,
        ctx: &LoadableComponentContext<Self>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>>>> {
        let link = ctx.link().clone();
        let remote = ctx.props().remote.clone();

        Box::pin(async move {
            let versions = pdm_client().remote_package_versions(&remote).await?;
            link.send_message(Msg::LoadFinished(versions));
            Ok(())
        })
    }

    fn update(&mut self, _ctx: &LoadableComponentContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::LoadFinished(nodes) => self.nodes = nodes,
            Msg::ShowAll(show_all) => self.show_all = show_all,
        }
        true
    }

    fn toolbar(&self, ctx: &LoadableComponentContext<Self>) -> Option<Html> {
        let props = ctx.props();
        let nodes = self.shown_nodes(props);
        if nodes.is_empty() {
            return None;
        }

        let toolbar = match &props.node {
            Some(_) => {
                let text = versions_as_text(nodes[0], props.remote_type);
                Toolbar::new().with_flex_spacer().with_child(
                    Button::new(tr!("Copy to clipboard"))
                        .icon_class("fa fa-clipboard")
                        .on_activate(move |_| copy_text_to_clipboard(&text)),
                )
            }
            None => {
                let differing = package_rows(&nodes, true)
                    .iter()
                    .filter(|row| row.differs)
                    .count();
                let complete = missing_nodes(&props.expected_nodes, &nodes).is_empty();
                let summary = match (differing, complete) {
                    (0, true) => tr!("All nodes have the same package versions."),
                    (0, false) => tr!("Nodes with available data have the same package versions."),
                    (_, true) => tr!("{n} package differs between the nodes."
                        | "{n} packages differ between the nodes." % differing),
                    (_, false) => tr!("{n} package differs between nodes with available data."
                        | "{n} packages differ between nodes with available data." % differing),
                };
                Toolbar::new()
                    .with_child(Container::new().with_child(summary))
                    .with_flex_spacer()
                    .with_child(
                        Checkbox::new()
                            .box_label(tr!("Show all packages"))
                            .checked(self.show_all)
                            .on_change(ctx.link().callback(Msg::ShowAll)),
                    )
            }
        };

        Some(toolbar.border_bottom(true).into())
    }

    fn main_view(&self, ctx: &LoadableComponentContext<Self>) -> Html {
        let props = ctx.props();
        let compare = props.node.is_none();
        let nodes = self.shown_nodes(props);

        if nodes.is_empty() {
            return Container::new()
                .class(FlexFit)
                .padding(2)
                .with_child(tr!("No package version data"))
                .into();
        }

        let missing = missing_nodes(&props.expected_nodes, &nodes);
        let content = Column::new()
            .class(FlexFit)
            .with_optional_child((!missing.is_empty()).then(|| {
                Container::new()
                    .padding(2)
                    .class(FontColor::Warning)
                    .with_child(tr!(
                        "No package data is available for these nodes: {0}",
                        missing.join(", ")
                    ))
            }));

        let mut rows = info_rows(&nodes);
        rows.extend(
            package_rows(&nodes, compare)
                .into_iter()
                .filter(|row| !compare || self.show_all || row.differs),
        );

        let store = Store::new();
        store.set_data(rows);

        content
            .with_child(
                DataTable::new(Self::columns(&nodes, compare), store)
                    .striped(true)
                    .borderless(true)
                    .class(FlexFit),
            )
            .into()
    }
}

fn missing_nodes<'a>(expected: &'a [String], nodes: &[&NodePackageVersions]) -> Vec<&'a str> {
    let mut missing: Vec<_> = expected
        .iter()
        .filter(|name| !nodes.iter().any(|node| &node.node == *name))
        .map(String::as_str)
        .collect();
    missing.sort_unstable();
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_release_of_packages() {
        assert_eq!(
            kernel_release("proxmox-kernel-6.17.2-1-pve-signed"),
            Some("6.17.2-1-pve")
        );
        assert_eq!(
            kernel_release("proxmox-kernel-6.8.12-4-pve"),
            Some("6.8.12-4-pve")
        );
        assert_eq!(
            kernel_release("pve-kernel-5.15.158-2-pve"),
            Some("5.15.158-2-pve")
        );
        assert_eq!(kernel_release("proxmox-kernel-6.17"), None);
        assert_eq!(kernel_release("proxmox-kernel-helper"), None);
        assert_eq!(kernel_release("proxmox-ve"), None);
    }

    fn node(name: &str, running_kernel: &str, packages: &[(&str, &str)]) -> NodePackageVersions {
        NodePackageVersions {
            node: name.into(),
            last_refresh: 0,
            running_kernel: Some(running_kernel.into()),
            running_version: None,
            versions: packages
                .iter()
                .map(|(package, version)| NodePackage {
                    package: package.to_string(),
                    version: Some(version.to_string()),
                    state: PackageState::Installed,
                })
                .collect(),
        }
    }

    #[test]
    fn newer_kernel_detection() {
        let packages = [
            ("proxmox-kernel-6.17", "6.17.4-1"),
            ("proxmox-kernel-6.17.4-1-pve-signed", "6.17.4-1"),
            ("proxmox-kernel-6.17.2-1-pve-signed", "6.17.2-1"),
        ];
        assert_eq!(
            newer_installed_kernel(&node("a", "6.17.2-1-pve", &packages)),
            Some("6.17.4-1-pve")
        );
        assert_eq!(
            newer_installed_kernel(&node("a", "6.17.4-1-pve", &packages)),
            None
        );
        // a kernel that is not from a package says nothing about the installed ones
        assert_eq!(
            newer_installed_kernel(&node("a", "6.18.0-custom", &packages)),
            None
        );
    }

    #[test]
    fn compare_installation_states_and_export() {
        let a = node("a", "6.17.2-1-pve", &[("qemu-server", "9.1.2")]);
        let mut b = a.clone();
        b.node = "b".into();
        for (state, text) in [
            (
                PackageState::NotCorrectlyInstalled,
                "not correctly installed",
            ),
            (PackageState::ResidualConfig, "residual config"),
        ] {
            b.versions[0].state = state;
            b.versions[0].version = None;
            assert!(package_rows(&[&a, &b], true)[0].differs);
            assert!(!package_rows(&[&b, &b], true)[0].differs);
            assert_eq!(
                versions_as_text(&b, RemoteType::Pve),
                format!("qemu-server: {text}\n")
            );
        }
        let mut c = b.clone();
        c.versions[0].state = PackageState::NotCorrectlyInstalled;
        assert!(package_rows(&[&b, &c], true)[0].differs);
        assert_eq!(
            missing_nodes(&["c".into(), "b".into(), "a".into()], &[&a]),
            ["b", "c"]
        );

        let mut kernels = node(
            "a",
            "6.17.2-1-pve",
            &[
                ("proxmox-kernel-6.17.2-1-pve-signed", "6.17.2-1"),
                ("proxmox-kernel-6.17.4-1-pve-signed", "6.17.4-1"),
            ],
        );
        kernels.versions[1].state = PackageState::NotCorrectlyInstalled;
        assert_eq!(newer_installed_kernel(&kernels), None);
    }

    #[test]
    fn compare_nodes() {
        let a = node(
            "a",
            "6.17.4-1-pve",
            &[
                ("pve-manager", "9.1.4"),
                ("proxmox-kernel-6.17.4-1-pve-signed", "6.17.4-1"),
                ("qemu-server", "9.1.2"),
            ],
        );
        let b = node(
            "b",
            "6.17.4-1-pve",
            &[
                ("pve-manager", "9.1.2"),
                ("proxmox-kernel-6.17.2-1-pve-signed", "6.17.2-1"),
                ("proxmox-kernel-6.17.4-1-pve-signed", "6.17.4-1"),
                ("qemu-server", "9.1.2"),
                ("zfsutils-linux", "2.3.4-pve1"),
            ],
        );

        let rows = package_rows(&[&a, &b], true);
        let packages: Vec<(&str, bool)> = rows
            .iter()
            .map(|row| (row.label.as_str(), row.differs))
            .collect();
        assert_eq!(
            packages,
            [
                ("pve-manager", true),
                ("qemu-server", false),
                ("zfsutils-linux", true),
            ]
        );

        let pve_manager = rows.iter().find(|row| row.label == "pve-manager").unwrap();
        assert!(pve_manager.cells[0].warning.is_none());
        assert!(pve_manager.cells[1].warning.is_some());

        let zfs = rows
            .iter()
            .find(|row| row.label == "zfsutils-linux")
            .unwrap();
        assert_eq!(zfs.cells[0].text, tr!("not installed"));
        assert!(matches!(zfs.cells[0].value, CellValue::Missing));
        assert!(zfs.cells[1].warning.is_none());

        // a single node lists its kernels too
        let rows = package_rows(&[&b], false);
        assert!(
            rows.iter()
                .any(|row| row.label == "proxmox-kernel-6.17.2-1-pve-signed")
        );
    }
}
