use std::rc::Rc;

use anyhow::Error;
use gloo_timers::callback::Timeout;
use pdm_api_types::folders::{
    folder_acl_path, folder_ancestry, folder_can_have_subfolders, folder_name,
};
use pdm_api_types::resource::ResourcesStatus;
use pdm_api_types::{PRIV_ACCESS_AUDIT, PRIV_ACCESS_MODIFY, PRIV_RESOURCE_AUDIT};
use pdm_search::Search;
use proxmox_yew_comp::utils::set_location_href;
use proxmox_yew_comp::{AclContext, AclPathCandidate, AclPathSelector, AclView};
use pwt::AsyncAbortGuard;
use pwt::css::{AlignItems, Flex, FlexFit, FontColor, FontStyle, JustifyContent};
use pwt::prelude::*;
use pwt::props::StorageLocation;
use pwt::state::{NavigationContainer, NavigationContext};
use pwt::widget::{
    Button, Column, Container, Fa, MiniScrollMode, Panel, Row, TabBarItem, TabPanel,
};
use yew::virtual_dom::{Key, VComp, VNode};
use yew_router::AnyRoute;
use yew_router::hooks::use_navigator;

use super::manager::{NewFolderParent, add_dialog, edit_dialog};
use super::summary::{Products, status_message, summary};
use super::{CatalogFolder, FolderCatalog, FolderScope};
use crate::LoadResult;
use crate::configuration::path_candidate;
use crate::guests::GuestPanel;
use crate::remotes::{FirewallTree, RemoteConfigPanel, RemoteTaskList, UpdateTree};
use crate::renderer::empty_state;
use crate::search_provider::get_search_provider;

/// How often the folder page reloads the status of the folder's subtree.
const STATUS_RELOAD_INTERVAL_MS: u32 = 30_000;

#[derive(Properties, PartialEq)]
pub(crate) struct FolderProps {
    pub path: String,
}

/// Why a folder page does not open, with a button to the nearest folder that does, or to the
/// remotes.
#[function_component]
pub(crate) fn FolderUnavailable(props: &FolderProps) -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    let ancestry: Vec<_> = folder_ancestry(&props.path).collect();
    let target = ancestry
        .into_iter()
        .rev()
        .filter_map(|path| catalog.folder(path))
        .find(|f| f.openable());
    let (href, label) = match target {
        Some(folder) => (folder.href(), folder.path().to_owned()),
        None => ("#/remotes".to_owned(), tr!("Remotes")),
    };
    let message = if catalog.is_loading() {
        tr!("Loading remotes...")
    } else {
        tr!("Folder '{0}' is not available", props.path)
    };
    Column::new()
        .class(FlexFit)
        .class(AlignItems::Center)
        .class(JustifyContent::Center)
        .gap(2)
        .attribute("role", "status")
        .with_child(Container::new().with_child(empty_state("folder-o", message, None)))
        .with_child(
            Button::new(label)
                .icon_class("fa fa-arrow-left")
                .on_activate(move |_| set_location_href(&href)),
        )
        .into()
}

/// The segments of the path of `folder`, with its ancestors muted and linked where the caller may
/// open them. The ancestors give way before `current`, which shows the folder itself.
fn breadcrumb(catalog: &FolderCatalog, folder: &CatalogFolder, current: Html) -> Html {
    let ancestors = folder.parent().map(|parent| {
        let ancestors = folder_ancestry(parent).map(|path| {
            let name = folder_name(path).to_owned();
            let label = match catalog.folder(path).filter(|f| f.openable()) {
                Some(ancestor) => {
                    html! { <a class="pdm-text-link" href={ancestor.href()}>{name}</a> }
                }
                None => html! { {name} },
            };
            html! { <>{label}<span aria-hidden="true">{" / "}</span></> }
        });
        html! { <span class="pdm-folder-ancestors">{for ancestors}</span> }
    });
    html! {
        <nav
            class="pdm-folder-path"
            aria-label={tr!("Folder path")}
            title={folder.path().to_owned()}
        >
            {ancestors}
            {current}
        </nav>
    }
}

/// The page of a folder: its health and the tabs of the global remote pages, limited to the
/// folder's subtree.
#[function_component]
pub(crate) fn FolderInventory(props: &FolderProps) -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    let acl = use_context::<AclContext>().expect("no ACL context");
    let permissions = use_context::<crate::PermissionStatus>();
    // the menu shows this page only for a folder the caller may read, but the catalog can
    // change before the menu does
    if !catalog.openable(&props.path) {
        return html! { <FolderUnavailable path={props.path.clone()} /> };
    }
    let privileges = PagePrivileges {
        resource_audit: acl.any_privs_below(&["resource"], PRIV_RESOURCE_AUDIT),
        acl_audit: acl.check_privs(&["access", "acl"], PRIV_ACCESS_AUDIT),
        acl_modify: acl.check_privs(&["access", "acl"], PRIV_ACCESS_MODIFY),
    };
    let page: Html = FolderPage {
        path: props.path.clone(),
        confirmed: catalog.is_ready() && permissions.is_some_and(|p| p.is_ready()),
        catalog,
        acl,
        privileges,
    }
    .into();
    html! {
        <ContextProvider<FolderScope> context={FolderScope(props.path.clone())}>
            {page}
        </ContextProvider<FolderScope>>
    }
}

/// What the caller may see and do on the folder page, as on the global pages.
#[derive(Clone, PartialEq)]
struct PagePrivileges {
    resource_audit: bool,
    acl_audit: bool,
    acl_modify: bool,
}

#[derive(Properties, PartialEq)]
struct FolderPage {
    path: String,
    catalog: FolderCatalog,
    acl: AclContext,
    privileges: PagePrivileges,
    /// Whether the server confirmed the catalog and the permissions, which decide the tabs.
    confirmed: bool,
}

impl FolderPage {
    /// The folder, which [`FolderInventory`] made sure the catalog holds.
    fn folder(&self) -> &CatalogFolder {
        self.catalog.folder(&self.path).unwrap()
    }
}

impl From<FolderPage> for VNode {
    fn from(page: FolderPage) -> Self {
        VComp::new::<FolderPageComp>(Rc::new(page), None).into()
    }
}

/// A dialog of the actions in the header of the page.
#[derive(Clone, Copy, PartialEq)]
enum PageDialog {
    Edit,
    AddSubfolder,
}

enum Msg {
    Load,
    Loaded(Result<ResourcesStatus, Error>),
    Dialog(Option<PageDialog>),
    Search(Search),
}

struct FolderPageComp {
    status: LoadResult<ResourcesStatus, Error>,
    /// When the shown status was loaded, while a later load failed.
    last: Option<String>,
    load: Option<AsyncAbortGuard>,
    reload: Option<Timeout>,
    dialog: Option<PageDialog>,
}

impl FolderPageComp {
    fn title(&self, props: &FolderPage) -> Html {
        let folder = props.folder();
        let current = html! { <span aria-current="page">{folder.name()}</span> };
        let path = breadcrumb(&props.catalog, folder, current);
        Row::new()
            .class("pdm-folder-title")
            .class(FontStyle::HeadlineMedium)
            .class(AlignItems::Baseline)
            .gap(2)
            .with_child(Fa::new("folder"))
            .with_child(path)
            .with_optional_child(folder.comment().map(|comment| {
                Container::from_tag("span")
                    .class("pdm-folder-comment")
                    .class(FontStyle::BodyLarge)
                    .attribute("title", comment.to_owned())
                    .with_child(comment)
            }))
            .into()
    }

    /// Nothing while the status is current, a spinner during the first load, and the reason
    /// with a retry after a failed one.
    fn status_slot(&self, ctx: &Context<Self>) -> Option<Html> {
        let loading = self.load.is_some();
        if let Some(message) = status_message(&self.status, self.last.as_deref()) {
            let reload = ctx.link().callback(|_| Msg::Load);
            let slot = Row::new()
                .class("pdm-folder-status")
                .class(AlignItems::Center)
                .gap(2)
                .with_child(Fa::new("exclamation-triangle").class(FontColor::Warning))
                .with_child(
                    Container::new()
                        .class("pwt-text-truncate")
                        .attribute("title", message.clone())
                        .with_child(message),
                )
                .with_child(Button::refresh(loading).on_activate(reload));
            return Some(slot.into());
        }
        (loading && !self.status.has_data()).then(|| {
            Container::new()
                .class("pdm-folder-status")
                .with_child(html! {
                    <i class="fa fa-refresh fa-spin" role="img" aria-label={tr!("Loading...")}/>
                })
                .into()
        })
    }
}

impl Component for FolderPageComp {
    type Message = Msg;
    type Properties = FolderPage;

    fn create(ctx: &Context<Self>) -> Self {
        ctx.link().send_message(Msg::Load);
        Self {
            status: LoadResult::new(),
            last: None,
            load: None,
            reload: None,
            dialog: None,
        }
    }

    fn changed(&mut self, ctx: &Context<Self>, old: &Self::Properties) -> bool {
        let (folder, old) = (ctx.props().folder(), old.folder());
        if (folder.pve_remotes(), folder.pbs_remotes()) != (old.pve_remotes(), old.pbs_remotes()) {
            self.status.clear();
            self.last = None;
            ctx.link().send_message(Msg::Load);
        }
        true
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Msg) -> bool {
        match msg {
            Msg::Load => {
                self.reload = None;
                self.load = None;
                // also without remotes in the catalog: a grant on an object shows it without
                // its remote
                let link = ctx.link().clone();
                let path = ctx.props().path.clone();
                // replacing the guard drops a load that is still running
                self.load = Some(AsyncAbortGuard::spawn(async move {
                    let result = crate::pdm_client().resources_status(Some(&path)).await;
                    link.send_message(Msg::Loaded(result.map_err(Error::from)));
                }));
            }
            Msg::Loaded(result) => {
                self.load = None;
                if result.is_ok() {
                    let now = (js_sys::Date::now() / 1000.) as i64;
                    self.last = Some(proxmox_yew_comp::utils::render_epoch_short(now));
                }
                self.status.update(result);
                let link = ctx.link().clone();
                self.reload = Some(Timeout::new(STATUS_RELOAD_INTERVAL_MS, move || {
                    link.send_message(Msg::Load)
                }));
            }
            Msg::Dialog(dialog) => self.dialog = dialog,
            Msg::Search(search) => {
                if let Some(provider) = get_search_provider(ctx) {
                    provider.search(search);
                }
                return false;
            }
        }
        true
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let props = ctx.props();
        let mut panel = Panel::new()
            .class("pdm-folder-panel")
            .class(Flex::None)
            .border(true)
            .title(self.title(props));
        if let Some(slot) = self.status_slot(ctx) {
            panel.add_tool(slot);
        }
        if props.privileges.acl_modify {
            let open = |dialog| ctx.link().callback(move |_| Msg::Dialog(Some(dialog)));
            if folder_can_have_subfolders(&props.path) {
                panel.add_tool(
                    Button::new(tr!("Add Subfolder"))
                        .icon_class("fa fa-plus")
                        .on_activate(open(PageDialog::AddSubfolder)),
                );
            }
            panel.add_tool(
                Button::new(tr!("Edit"))
                    .icon_class("fa fa-pencil")
                    .on_activate(open(PageDialog::Edit)),
            );
        }
        let on_search = ctx.link().callback(Msg::Search);
        if let Some(summary) = summary(props.folder(), self.status.data.as_ref(), on_search) {
            panel.add_child(summary);
        }
        let dialog = self.dialog.filter(|_| props.privileges.acl_modify);
        let dialog = dialog.map(|dialog| {
            let done = ctx.link().callback(|_| Msg::Dialog(None));
            match dialog {
                PageDialog::Edit => edit_dialog(&props.catalog, &props.path, done),
                PageDialog::AddSubfolder => add_dialog(
                    &props.catalog,
                    &props.acl,
                    NewFolderParent::Fixed(props.path.clone()),
                    done,
                ),
            }
        });
        let products = Products::of(props.folder(), self.status.data.as_ref());
        let tabs = folder_tabs(props.folder(), &props.catalog, &props.privileges, products);
        // until the catalog, the permissions and the status are known, the tab that the route
        // names can still appear
        let route = (props.confirmed && self.status.has_data()).then(|| {
            let tabs: Vec<Key> = tabs
                .bar
                .tabs
                .iter()
                .filter_map(|tab| tab.key.clone())
                .collect();
            html! { <TabRoute {tabs}/> }
        });
        Column::new()
            .class(FlexFit)
            .class("pwt-content-spacer")
            .gap(2)
            .with_child(panel)
            .with_child(
                NavigationContainer::new()
                    .with_child(tabs)
                    .with_optional_child(route),
            )
            .with_optional_child(dialog)
            .into()
    }
}

#[derive(Properties, PartialEq)]
struct TabRouteProps {
    tabs: Vec<Key>,
}

/// Replaces a route to a tab that the page does not show with the route to the tab shown instead.
#[function_component]
fn TabRoute(props: &TabRouteProps) -> Html {
    let nav = use_context::<NavigationContext>();
    let navigator = use_navigator();
    use_effect_with((nav, props.tabs.clone()), move |(nav, tabs)| {
        let route = nav.as_ref().and_then(|nav| shown_tab_route(nav, tabs));
        if let (Some(route), Some(navigator)) = (route, navigator) {
            navigator.replace(&AnyRoute::new(route));
        }
    });
    Html::default()
}

/// For a route naming none of the tabs, the route to the first tab, which the tab bar shows.
fn shown_tab_route(nav: &NavigationContext, tabs: &[Key]) -> Option<String> {
    let path = nav.path();
    if path.is_empty() || path == "_" || tabs.iter().any(|key| **key == *path) {
        return None;
    }
    let parent = nav.parent_path().unwrap_or_default();
    tabs.first().map(|shown| format!("{parent}/{shown}"))
}

/// The paths whose entries apply to the folder, nearest first: the folder, its ancestors, then
/// `/resource` and `/`, as the server evaluates them.
fn permission_paths(folder: &CatalogFolder) -> Rc<Vec<AttrValue>> {
    let mut paths: Vec<_> = folder
        .ancestry()
        .map(|path| AttrValue::from(folder_acl_path(path)))
        .collect();
    paths.reverse();
    paths.extend(["/resource".into(), "/".into()]);
    Rc::new(paths)
}

/// The folder and the ancestors the caller may open, as paths to grant on.
fn permission_candidates(
    folder: &CatalogFolder,
    catalog: &FolderCatalog,
) -> Rc<Vec<AclPathCandidate>> {
    let mut candidates: Vec<_> = folder
        .ancestry()
        .filter_map(|path| catalog.folder(path))
        .filter(|f| f.openable())
        .map(|f| path_candidate(f.acl_path()))
        .collect();
    candidates.reverse();
    Rc::new(candidates)
}

/// The tabs of the global pages for the folder's subtree, each where the caller has the
/// privilege that the global tab requires. Keyed by the tabs shown, so that a route to a tab
/// the permissions add later still opens it.
fn folder_tabs(
    folder: &CatalogFolder,
    catalog: &FolderCatalog,
    privileges: &PagePrivileges,
    products: Products,
) -> TabPanel {
    let tab = |key: &'static str, text: String, icon: &'static str| {
        TabBarItem::new().key(key).label(text).icon_class(icon)
    };
    // with the summary above, a short window scrolls the page instead of hiding the tab content
    let mut tabs = TabPanel::new()
        .router(true)
        .class(FlexFit)
        .min_height(300)
        .scroll_mode(MiniScrollMode::Arrow)
        .state_id(StorageLocation::session("FolderPanelState"));
    let mut keys = Vec::new();
    if privileges.resource_audit && products.pve {
        keys.push("guests");
        tabs.add_item_builder(tab("guests", tr!("Guests"), "fa fa-desktop"), |_| {
            GuestPanel::new().into()
        });
    }
    keys.push("remotes");
    tabs.add_item_builder(tab("remotes", tr!("Remotes"), "fa fa-server"), |tab| {
        yew::props!(RemoteConfigPanel {
            visible: tab.visible
        })
        .into()
    });
    keys.push("tasks");
    tabs.add_item_builder(tab("tasks", tr!("Tasks"), "fa fa-book"), |_| {
        RemoteTaskList::new().into()
    });
    if privileges.resource_audit {
        keys.push("updates");
        tabs.add_item_builder(tab("updates", tr!("Updates"), "fa fa-refresh"), |_| {
            UpdateTree::new().into()
        });
    }
    if folder.pve_remotes() > 0 {
        keys.push("firewall");
        tabs.add_item_builder(tab("firewall", tr!("Firewall"), "fa fa-shield"), |_| {
            FirewallTree::new().into()
        });
    }
    keys.push("notes");
    let params = serde_json::json!({ "folder": folder.path() });
    let editable = privileges.acl_modify;
    tabs.add_item_builder(
        tab("notes", tr!("Notes"), "fa fa-sticky-note-o"),
        move |_| {
            let url = "/config/folders/notes".into();
            crate::widget::config_notes(url, Some(params.clone()), editable).into()
        },
    );
    if privileges.acl_audit {
        keys.push("permissions");
        let paths = permission_paths(folder);
        let candidates = permission_candidates(folder, catalog);
        let path = folder.acl_path();
        tabs.add_item_builder(
            tab("permissions", tr!("Permissions"), "fa fa-unlock"),
            move |_| {
                let view = AclView::new()
                    .exact_paths(paths.clone())
                    .allow_remove(false);
                if !editable {
                    return view.into();
                }
                let selector = AclPathSelector::new()
                    .class("pdm-acl-path")
                    .candidates(candidates.clone())
                    .read_only(true)
                    .default_path(path.clone());
                crate::configuration::with_permission_editors(view, selector, "ResourceAuditor")
                    .into()
            },
        );
    }
    tabs.key(keys.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::test_catalog;
    use serde_json::json;

    fn catalog(pve: usize, pbs: usize) -> FolderCatalog {
        let remote = |i, ty| json!({"id": format!("{ty}{i}"), "ty": ty, "folder": "eu/at"});
        let remotes: Vec<_> = (0..pve)
            .map(|i| remote(i, "pve"))
            .chain((0..pbs).map(|i| remote(i, "pbs")))
            .collect();
        test_catalog(json!({
            "folders": [
                {"folder": "eu", "ancestor-only": true},
                {"folder": "eu/at", "comment": "Vienna", "ancestor-only": false},
            ],
            "remotes": remotes,
        }))
    }

    #[test]
    fn folder_tabs_use_the_catalog_and_global_read_gates() {
        let mut privileges = PagePrivileges {
            resource_audit: false,
            acl_audit: false,
            acl_modify: false,
        };
        let keys = |catalog: &FolderCatalog, privileges: &PagePrivileges, status| {
            let folder = catalog.folder("eu/at").unwrap();
            folder_tabs(folder, catalog, privileges, Products::of(folder, status))
                .bar
                .tabs
                .into_iter()
                .map(|tab| tab.key.unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(&catalog(0, 0), &privileges, None),
            ["remotes", "tasks", "notes"]
        );
        privileges.resource_audit = true;
        privileges.acl_audit = true;
        assert_eq!(
            keys(&catalog(0, 1), &privileges, None),
            ["remotes", "tasks", "updates", "notes", "permissions"]
        );
        // a guest granted directly, without audit on its remote
        let mut status = ResourcesStatus::default();
        status.lxc.stopped = 1;
        assert_eq!(
            keys(&catalog(0, 0), &privileges, Some(&status)),
            [
                "guests",
                "remotes",
                "tasks",
                "updates",
                "notes",
                "permissions"
            ]
        );
        assert_eq!(
            keys(&catalog(1, 1), &privileges, None),
            [
                "guests",
                "remotes",
                "tasks",
                "updates",
                "firewall",
                "notes",
                "permissions"
            ]
        );
    }

    #[test]
    fn a_route_to_a_hidden_tab_names_the_shown_one() {
        let tabs: Vec<Key> = vec!["guests".into(), "remotes".into()];
        let route =
            |path| shown_tab_route(&NavigationContext::from_path(path).child_context(), &tabs);
        assert_eq!(
            route("/folder-at/permissions").as_deref(),
            Some("/folder-at/guests")
        );
        assert_eq!(route("/folder-at/remotes"), None);
        assert_eq!(route("/folder-at"), None);
        assert_eq!(route("/folder-at/_"), None);
    }

    #[test]
    fn permissions_list_the_evaluated_paths_nearest_first() {
        let catalog = catalog(0, 0);
        let folder = catalog.folder("eu/at").unwrap();
        let paths: Vec<_> = permission_paths(folder)
            .iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(paths, ["/folder/eu/at", "/folder/eu", "/resource", "/"]);
        let candidates: Vec<_> = permission_candidates(folder, &catalog)
            .iter()
            .map(|c| c.path.to_string())
            .collect();
        assert_eq!(candidates, ["/folder/eu/at"]);
    }

    #[test]
    fn failed_refresh_keeps_the_last_success_in_the_band() {
        let empty = catalog(0, 0);
        assert!(summary(empty.folder("eu/at").unwrap(), None, Callback::noop()).is_none());
        let catalog = catalog(1, 1);
        let folder = catalog.folder("eu/at").unwrap();
        assert!(summary(folder, None, Callback::noop()).is_some());
        let mut status = LoadResult::new();
        status.update(Err(Error::msg("site unavailable")));
        assert_eq!(
            status_message(&status, None).as_deref(),
            Some("Status unavailable: site unavailable")
        );
        status.update(Ok(ResourcesStatus::default()));
        status.update(Err(Error::msg("network error")));
        assert!(status.data.is_some());
        assert_eq!(
            status_message(&status, Some("12:00")).as_deref(),
            Some("Showing status from 12:00: network error")
        );
        assert!(summary(folder, status.data.as_ref(), Callback::noop()).is_some());
    }
}
