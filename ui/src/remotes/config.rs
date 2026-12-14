use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use anyhow::Error;

use proxmox_schema::property_string::PropertyString;

use crate::remotes::RemoteCertCheck;
use crate::remotes::edit_remote::EditRemote;
use crate::remotes::remove_remote::RemoveRemote;
use crate::remotes::{remote_status_display, updates};

use pdm_api_types::folders::folder_relative;
use pdm_api_types::remotes::{ListedRemote, Remote, RemoteStatusSummary};
use pdm_api_types::resource::RemoteStatus;
use pdm_api_types::{PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_MODIFY};
use proxmox_yew_comp::AclContext;
use proxmox_yew_comp::percent_encoding::percent_encode_component;
use proxmox_yew_comp::utils::{format_duration_human, render_epoch};

use serde_json::{Value, json};
use yew::virtual_dom::{Key, VComp, VNode};

use pwt::prelude::*;
use pwt::state::{Selection, Store};
use pwt::widget::data_table::{DataTable, DataTableColumn, DataTableHeader, DataTableMouseEvent};
use pwt::widget::{
    Button, Column, Container, Fa, Row, Toolbar, Tooltip, error_message,
    menu::{Menu, MenuButton, MenuItem},
};

use proxmox_yew_comp::{
    LoadableComponent, LoadableComponentContext, LoadableComponentMaster,
    LoadableComponentScopeExt, LoadableComponentState,
};

use pdm_api_types::remotes::{NodeUrl, RemoteType};

use crate::compare_package_versions;
use crate::folders::{
    FolderCatalog, MoveTarget, add_existing_dialog, has_filing_candidates, may_file, move_dialog,
};
use crate::renderer::{empty_state, remote_icon, remote_type_short_name};
use crate::widget::{DetailsSection, details_action, details_dialog};

/// Reload interval, so that the status and the time since the last collection stay current.
const RELOAD_INTERVAL_MS: u32 = 30_000;

/// A configured remote with its status, if that could be loaded.
#[derive(Clone, PartialEq)]
struct RemoteEntry {
    remote: Remote,
    cluster: bool,
    status: Option<RemoteStatusSummary>,
}

impl RemoteEntry {
    /// The status that the details show, a disabled remote is not queried and has none of its own.
    fn details(&self) -> Option<&RemoteStatusSummary> {
        self.status.as_ref().filter(|_| !self.remote.is_disabled())
    }
}

async fn delete_item(key: Key, delete_token: bool) -> Result<(), Error> {
    let id = key.to_string();
    let param = Some(json!({
        "delete-token": delete_token,
    }));
    let url = format!("/remotes/remote/{}", percent_encode_component(&id));
    proxmox_yew_comp::http_delete(&url, param).await?;
    Ok(())
}

pub async fn create_remote(mut data: Value, remote_type: RemoteType) -> Result<(), Error> {
    if data.get("nodes").is_none() {
        let nodes = vec![PropertyString::new(NodeUrl {
            hostname: data["hostname"].as_str().unwrap_or_default().to_string(),
            fingerprint: data["fingerprint"].as_str().map(|fp| fp.to_string()),
        })];
        data["nodes"] = serde_json::to_value(nodes)?;
    }
    data["type"] = match remote_type {
        RemoteType::Pve => "pve",
        RemoteType::Pbs => "pbs",
    }
    .into();

    let remote: Remote = serde_json::from_value(data.clone())?;

    let mut params = serde_json::to_value(remote)?;
    if let Some(token) = data["create-token"].as_str() {
        params["create-token"] = token.into();
    }

    proxmox_yew_comp::http_post("/remotes/remote", Some(params))
        .await
        .map_err(crate::shown_error)
}

#[derive(PartialEq, Properties)]
pub struct RemoteConfigPanel {
    #[prop_or(true)]
    pub visible: bool,
}

impl RemoteConfigPanel {
    pub fn new() -> Self {
        yew::props!(Self {})
    }
}

#[derive(PartialEq)]
pub enum ViewState {
    Add(RemoteType),
    AddExisting,
    /// Move the selected remote to another folder, or out of its folder.
    Move(MoveTarget),
    Edit,
    Remove,
    CheckCertificate,
    /// The details of the connection to a remote.
    Details(Key),
}

pub enum Msg {
    RefreshVersions,
    RemoveItem(bool),
    /// The loaded remotes and their status.
    Loaded(
        Result<Vec<ListedRemote>, String>,
        Result<Vec<RemoteStatusSummary>, String>,
    ),
    UpdateAcl(AclContext),
    UpdateCatalog(FolderCatalog),
}

pub struct PbsRemoteConfigPanel {
    state: LoadableComponentState<ViewState>,
    store: Store<RemoteEntry>,
    selection: Selection,
    remote_list_columns: Rc<Vec<DataTableHeader<RemoteEntry>>>,
    load_error: Option<String>,
    /// Whether the list of remotes loaded once, so that an empty store means there are none.
    loaded: bool,
    refresh_versions: Cell<bool>,
    status_error: Option<String>,
    /// The folder page that shows the list, which limits it to the folder's subtree.
    folder: Option<String>,
    catalog: FolderCatalog,
    /// Whether the columns include the configuration, see [`Self::shows_configuration`].
    columns_show_configuration: bool,
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
    _catalog_handle: ContextHandle<FolderCatalog>,
}

pwt::impl_deref_mut_property!(
    PbsRemoteConfigPanel,
    state,
    LoadableComponentState<ViewState>
);

impl LoadableComponent for PbsRemoteConfigPanel {
    type Message = Msg;
    type Properties = RemoteConfigPanel;
    type ViewState = ViewState;

    fn load(
        &self,
        ctx: &LoadableComponentContext<Self>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>>>> {
        let link = ctx.link().clone();
        let refresh_versions = self.refresh_versions.take();
        let folder = self.folder.clone();
        Box::pin(async move {
            let client = crate::pdm_client();
            let folder = folder.as_deref();
            let (remotes, status) = futures::join!(
                client.list_remotes(folder),
                client.remote_status_with_versions(folder, refresh_versions)
            );
            // Errors are shown inline, as a failed load would replace an open dialog.
            link.send_message(Msg::Loaded(
                remotes.map_err(|err| crate::error_text(&err)),
                status.map_err(|err| crate::error_text(&err)),
            ));
            Ok(())
        })
    }

    fn create(ctx: &LoadableComponentContext<Self>) -> Self {
        ctx.link().repeated_load(RELOAD_INTERVAL_MS);

        let store =
            Store::with_extract_key(|record: &RemoteEntry| Key::from(record.remote.id.clone()));

        let selection = Selection::new().on_select({
            let link = ctx.link().clone();
            move |_| link.send_redraw()
        });

        let (catalog, _catalog_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateCatalog))
            .expect("no folder catalog");
        let folder = crate::folders::FolderScope::of(ctx.link());
        let remote_list_columns = remote_list_columns(ctx, &catalog, folder.as_deref(), false);

        let (acl_context, _acl_context_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .expect("acl context not present");

        Self {
            state: LoadableComponentState::new(),
            store,
            selection,
            remote_list_columns,
            folder,
            catalog,
            columns_show_configuration: false,
            _catalog_handle,
            load_error: None,
            loaded: false,
            refresh_versions: Cell::new(ctx.props().visible),
            status_error: None,
            acl_context,
            _acl_context_handle,
        }
    }

    fn changed(&mut self, ctx: &LoadableComponentContext<Self>, old: &Self::Properties) -> bool {
        if ctx.props().visible && !old.visible {
            self.refresh_versions.set(true);
            ctx.link().send_reload();
        }
        true
    }

    fn update(&mut self, ctx: &LoadableComponentContext<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::RefreshVersions => {
                self.refresh_versions.set(true);
                ctx.link().send_reload();
                false
            }
            Msg::RemoveItem(v) => {
                if let Some(key) = self.selection.selected_key() {
                    let link = ctx.link().clone();
                    let catalog = self.catalog.clone();
                    self.spawn(async move {
                        match delete_item(key, v).await {
                            Ok(()) => catalog.refresh(),
                            Err(err) => link.show_error(
                                tr!("Unable to remove remote"),
                                crate::error_text(&err),
                                true,
                            ),
                        }
                        link.send_reload();
                    })
                }
                false
            }
            Msg::Loaded(remotes, status) => {
                // The configuration stays usable if the status cannot be loaded.
                let mut status: HashMap<String, RemoteStatusSummary> = match status {
                    Ok(status) => {
                        self.status_error = None;
                        status
                            .into_iter()
                            .map(|status| (status.collection.remote.clone(), status))
                            .collect()
                    }
                    Err(err) => {
                        self.status_error = Some(err);
                        HashMap::new()
                    }
                };

                match remotes {
                    Ok(remotes) => {
                        self.load_error = None;
                        self.loaded = true;
                        self.store.write().set_data(
                            remotes
                                .into_iter()
                                .map(|entry| RemoteEntry {
                                    status: status.remove(&entry.id),
                                    cluster: crate::is_cluster(&entry),
                                    remote: entry.remote,
                                })
                                .collect(),
                        );
                    }
                    Err(err) => self.load_error = Some(err),
                }
                self.update_columns(ctx, false);
                true
            }
            Msg::UpdateCatalog(catalog) => {
                self.catalog = catalog;
                self.update_columns(ctx, true);
                true
            }
            Msg::UpdateAcl(acl_context) => {
                self.acl_context = acl_context;
                self.update_columns(ctx, false);
                true
            }
        }
    }

    fn toolbar(&self, ctx: &LoadableComponentContext<Self>) -> Option<Html> {
        let link = ctx.link();

        let selected = self.selection.selected_key().map(|key| key.to_string());
        // adding and removing remotes is checked on /resource itself
        let may_add_or_remove = self
            .acl_context
            .check_privs(&["resource"], PRIV_RESOURCE_MODIFY);
        let may_edit = selected
            .as_deref()
            .is_some_and(|id| may_edit_remote(&self.acl_context, id));
        // probing the certificates needs less than storing a changed fingerprint
        let may_check = selected.as_deref().is_some_and(|id| {
            self.acl_context
                .check_privs(&["resource", id], PRIV_RESOURCE_AUDIT)
        });
        let may_file = may_file(&self.acl_context);
        let can_remove_home = may_file
            || !self.selection.selected_key().is_some_and(|key| {
                self.store
                    .read()
                    .lookup_record(&key)
                    .is_some_and(|e| e.remote.folder.is_some())
            });
        let in_folder = self.folder.is_some();
        let show_writes = self.shows_configuration() || (in_folder && may_file);
        let has_details = self.selection.selected_key().is_some_and(|key| {
            let store = self.store.read();
            store
                .lookup_record(&key)
                .is_some_and(|entry| entry.details().is_some())
        });
        let blocked = |allowed: bool, privilege: &str| {
            (selected.is_some() && !allowed).then(|| tr!("Requires the {0} privilege", privilege))
        };

        let mut toolbar = Toolbar::new()
            .class("pwt-overflow-hidden")
            .class("pwt-border-bottom");
        if show_writes {
            let mut menu = Menu::new();
            if in_folder {
                menu.add_item(
                    MenuItem::new(tr!("Existing Remotes"))
                        .icon_class("fa fa-sign-in")
                        .on_select(link.change_view_callback(|_| Some(ViewState::AddExisting))),
                );
                menu.add_separator();
            }
            for (ty, name) in [
                (RemoteType::Pve, "Proxmox VE"),
                (RemoteType::Pbs, "Proxmox Backup Server"),
            ] {
                let label = if in_folder {
                    new_remote_label(ty)
                } else {
                    name.into()
                };
                menu.add_item(
                    MenuItem::new(label)
                        .icon_class(format!("fa fa-{}", remote_icon(ty, false)))
                        .disabled(in_folder && !may_add_or_remove)
                        .on_select(link.change_view_callback(move |_| Some(ViewState::Add(ty)))),
                );
            }
            // A folder page files what it adds, be it an existing or a new remote, so adding
            // there needs the privilege to file remotes.
            let add_requires = if in_folder {
                (!may_file).then_some("Access.Modify")
            } else {
                (!may_add_or_remove).then_some("Resource.Modify")
            };
            toolbar.add_child(
                Tooltip::new(
                    MenuButton::new(tr!("Add"))
                        .show_arrow(true)
                        .disabled(add_requires.is_some())
                        .menu(menu),
                )
                .tip(add_requires.map(|privilege| tr!("Requires the {0} privilege", privilege))),
            );
            toolbar.add_spacer();
            toolbar.add_child(
                Tooltip::new(
                    Button::new(tr!("Edit"))
                        .disabled(!may_edit)
                        .on_activate(link.change_view_callback(|_| Some(ViewState::Edit))),
                )
                .tip(blocked(may_edit, "Resource.Modify")),
            );
            let may_move = may_edit && may_file;
            // moving needs a folder to move to, or to leave
            if self.catalog.folders().next().is_some() {
                toolbar.add_child(
                    Tooltip::new(Button::new(tr!("Move")).disabled(!may_move).on_activate(
                        link.change_view_callback(|_| Some(ViewState::Move(MoveTarget::Picked))),
                    ))
                    .tip(
                        blocked(may_edit, "Resource.Modify")
                            .or_else(|| blocked(may_file, "Access.Modify")),
                    ),
                );
            }
            let may_remove = may_add_or_remove && can_remove_home;
            // In the list of a folder, removing a remote can also mean taking it out of the
            // folder, so the user picks which one.
            let (remove, may_remove_any): (Html, bool) = if in_folder {
                let menu = Menu::new()
                    .with_item(
                        MenuItem::new(tr!("Remove from Folder"))
                            .icon_class("fa fa-folder-o")
                            .disabled(!may_move)
                            .on_select(link.change_view_callback(|_| {
                                Some(ViewState::Move(MoveTarget::NoFolder))
                            })),
                    )
                    .with_item(
                        MenuItem::new(tr!("Remove from Datacenter Manager"))
                            .icon_class("fa fa-trash-o")
                            .disabled(!may_remove)
                            .on_select(link.change_view_callback(|_| Some(ViewState::Remove))),
                    );
                let button = MenuButton::new(tr!("Remove"))
                    .show_arrow(true)
                    .disabled(selected.is_none() || !(may_move || may_remove))
                    .menu(menu);
                (button.into(), may_edit || may_add_or_remove)
            } else {
                let button = Button::new(tr!("Remove"))
                    .disabled(selected.is_none() || !may_remove)
                    .on_activate(link.change_view_callback(|_| Some(ViewState::Remove)));
                (button.into(), may_add_or_remove)
            };
            toolbar.add_child(
                Tooltip::new(remove).tip(
                    blocked(may_remove_any, "Resource.Modify")
                        .or_else(|| blocked(can_remove_home, "Access.Modify")),
                ),
            );
        }
        let toolbar = toolbar
            .with_child(
                Tooltip::new(
                    Button::new(tr!("Check Certificate"))
                        .disabled(!may_check)
                        .on_activate(
                            link.change_view_callback(|_| Some(ViewState::CheckCertificate)),
                        ),
                )
                .tip(blocked(may_check, "Resource.Audit")),
            )
            .with_child(
                Button::new(tr!("Details"))
                    .disabled(!has_details)
                    .on_activate(link.change_view_callback({
                        let selection = self.selection.clone();
                        move |_| selection.selected_key().map(ViewState::Details)
                    })),
            )
            .with_flex_spacer()
            .with_child({
                let loading = self.loading();
                let link = ctx.link().clone();
                Button::refresh(loading).onclick(move |_| link.send_message(Msg::RefreshVersions))
            });

        Some(toolbar.into())
    }

    fn main_view(&self, ctx: &LoadableComponentContext<Self>) -> Html {
        let columns = Rc::clone(&self.remote_list_columns);
        let link = ctx.link().clone();
        let acl_context = self.acl_context.clone();
        let status_error = self.status_error.as_ref().map(|err| {
            error_message(&tr!("Could not load the status of the remotes: {0}", err)).padding(2)
        });

        Column::new()
            .class(pwt::css::FlexFit)
            .with_optional_child(
                self.load_error
                    .as_deref()
                    .map(|err| error_message(err).padding(2)),
            )
            .with_optional_child(status_error)
            .with_child(
                if self.loaded && self.store.read().is_empty() && self.folder.is_some() {
                    self.empty_folder(ctx)
                } else if self.loaded && self.store.read().is_empty() {
                    let hint = crate::renderer::no_remotes_hint(
                        &self.acl_context,
                        tr!("Add a Proxmox VE or Proxmox Backup Server remote to list it here."),
                    );
                    empty_state("server", tr!("No remotes available"), hint)
                } else {
                    DataTable::new(Rc::clone(&columns), self.store.clone())
                        .key(columns_key(&columns))
                        .class(pwt::css::FlexFit)
                        .selection(self.selection.clone())
                        .on_row_dblclick(move |event: &mut DataTableMouseEvent| {
                            if may_edit_remote(&acl_context, &event.record_key) {
                                link.change_view(Some(ViewState::Edit));
                            }
                        })
                        .into()
                },
            )
            .into()
    }

    fn dialog_view(
        &self,
        ctx: &LoadableComponentContext<Self>,
        view_state: &Self::ViewState,
    ) -> Option<Html> {
        match view_state {
            ViewState::Add(ty) => Some(self.create_add_dialog(ctx, *ty)),
            ViewState::AddExisting => self.folder.as_deref().map(|folder| {
                let done = ctx.link().change_view_callback(|_| None);
                add_existing_dialog(&self.catalog, &self.acl_context, folder, done)
            }),
            ViewState::Edit => self
                .selection
                .selected_key()
                .map(|key| self.create_edit_dialog(ctx, key)),
            ViewState::Move(target) => self.selection.selected_key().map(|key| {
                let done = ctx.link().change_view_callback(|_| None);
                move_dialog(&self.catalog, &self.acl_context, &key, *target, done)
            }),
            ViewState::Remove => self
                .selection
                .selected_key()
                .map(|key| self.create_remove_remote_dialog(ctx, key)),
            ViewState::CheckCertificate => self.selection.selected_key().and_then(|key| {
                self.store.read().lookup_record(&key).cloned().map(|entry| {
                    RemoteCertCheck::new(entry.remote)
                        .on_close(ctx.link().change_view_callback(|_| None))
                        .into()
                })
            }),
            ViewState::Details(key) => {
                let store = self.store.read();
                let entry = store.lookup_record(key)?;
                let status = entry.details()?;
                let dialog = details_dialog(
                    tr!("Remote {0}", key.to_string()),
                    &status_details(status, entry.remote.nodes.len() == 1),
                    ctx.link().change_view_callback(|_| None),
                );
                Some(dialog.into())
            }
        }
    }
}

impl PbsRemoteConfigPanel {
    /// Whether to show what only who may change a remote needs: the credentials and the actions
    /// that change the configuration.
    fn shows_configuration(&self) -> bool {
        self.acl_context
            .check_privs(&["resource"], PRIV_RESOURCE_MODIFY)
            || self
                .store
                .read()
                .data()
                .iter()
                .any(|e| may_edit_remote(&self.acl_context, &e.remote.id))
    }

    fn update_columns(&mut self, ctx: &LoadableComponentContext<Self>, force: bool) {
        let configuration = self.shows_configuration();
        if force || configuration != self.columns_show_configuration {
            self.columns_show_configuration = configuration;
            self.remote_list_columns =
                remote_list_columns(ctx, &self.catalog, self.folder.as_deref(), configuration);
        }
    }

    /// The empty list of a folder, with the actions of its Add menu for who may use them.
    fn empty_folder(&self, ctx: &LoadableComponentContext<Self>) -> Html {
        let link = ctx.link();
        let acl = &self.acl_context;
        let may_file = may_file(acl);
        let may_add = acl.check_privs(&["resource"], PRIV_RESOURCE_MODIFY);
        let new_remote = |ty: RemoteType| {
            Button::new(new_remote_label(ty))
                .on_activate(link.change_view_callback(move |_| Some(ViewState::Add(ty))))
        };
        let no_candidates = self.catalog.is_ready()
            && self
                .folder
                .as_deref()
                .is_some_and(|folder| !has_filing_candidates(&self.catalog, acl, folder));
        let actions = may_file.then(|| {
            let mut existing = Button::new(tr!("Add Existing Remotes"))
                .disabled(no_candidates)
                .on_activate(link.change_view_callback(|_| Some(ViewState::AddExisting)));
            if !no_candidates {
                existing.add_class(pwt::css::ColorScheme::Primary);
            }
            Row::new()
                .gap(2)
                .with_child(
                    Tooltip::new(existing)
                        .tip(no_candidates.then(|| tr!("No existing remotes available to move"))),
                )
                .with_optional_child(may_add.then(|| new_remote(RemoteType::Pve)))
                .with_optional_child(may_add.then(|| new_remote(RemoteType::Pbs)))
        });
        Column::new()
            .class(pwt::css::FlexFit)
            .class(pwt::css::AlignItems::Center)
            .class(pwt::css::JustifyContent::Center)
            .gap(2)
            .with_child(Container::new().with_child(empty_state(
                "server",
                tr!("No visible remotes in this folder"),
                None,
            )))
            .with_optional_child(actions)
            .into()
    }

    fn create_add_dialog(
        &self,
        ctx: &LoadableComponentContext<Self>,
        remote_type: RemoteType,
    ) -> Html {
        let catalog = self.catalog.clone();
        super::AddWizard::new(remote_type)
            .on_close(ctx.link().change_view_callback(|_| None))
            .on_submit(move |data| {
                let catalog = catalog.clone();
                async move {
                    create_remote(data, remote_type).await?;
                    catalog.refresh();
                    Ok(())
                }
            })
            .into()
    }

    fn create_edit_dialog(&self, ctx: &LoadableComponentContext<Self>, key: Key) -> Html {
        EditRemote::new(&key)
            .on_done(ctx.link().change_view_callback(|_| None))
            .into()
    }

    fn create_remove_remote_dialog(&self, ctx: &LoadableComponentContext<Self>, key: Key) -> Html {
        let link = ctx.link().clone();
        let close = link.change_view_callback(|_| None);

        let disabled = self
            .store
            .read()
            .lookup_record(&key)
            .is_some_and(|entry| entry.remote.is_disabled());
        RemoveRemote::new(key.to_string(), disabled)
            .on_dismiss(close.clone())
            .on_confirm(Callback::from(move |v| {
                link.send_message(Msg::RemoveItem(v));
                link.change_view(None);
            }))
            .into()
    }
}

/// The action that adds a new remote on a folder page, which can add existing remotes as well.
fn new_remote_label(ty: RemoteType) -> String {
    match ty {
        RemoteType::Pve => tr!("New {0} Remote", "Proxmox VE"),
        RemoteType::Pbs => tr!("New {0} Remote", "Proxmox Backup Server"),
    }
}

/// Whether the user may change the configuration of the remote.
fn may_edit_remote(acl_context: &AclContext, id: &str) -> bool {
    acl_context.check_privs(&["resource", id], PRIV_RESOURCE_MODIFY)
}

impl From<RemoteConfigPanel> for VNode {
    fn from(val: RemoteConfigPanel) -> Self {
        let comp = VComp::new::<LoadableComponentMaster<PbsRemoteConfigPanel>>(Rc::new(val), None);
        VNode::from(comp)
    }
}

/// The column names, as the key of the table. A mounted table keeps the column widths it measured
/// when its columns change, which leaves the last column of the rows empty.
fn columns_key(columns: &[DataTableHeader<RemoteEntry>]) -> Key {
    let names: Vec<&str> = columns
        .iter()
        .map(|header| match header {
            DataTableHeader::Single(column) => column.name.as_str(),
            DataTableHeader::Group(group) => group.name.as_str(),
        })
        .collect();
    Key::from(names.join("\n"))
}

/// The columns for everyone, with the credentials before the status for who may change a remote.
fn remote_list_columns(
    ctx: &LoadableComponentContext<PbsRemoteConfigPanel>,
    catalog: &FolderCatalog,
    folder: Option<&str>,
    configuration: bool,
) -> Rc<Vec<DataTableHeader<RemoteEntry>>> {
    let link = ctx.link().clone();
    let mut columns = vec![
        DataTableColumn::new(tr!("Remote"))
            .width("minmax(10rem, 16rem)")
            .render(|item: &RemoteEntry| {
                let icon = remote_icon(item.remote.ty, item.cluster);
                let href = format!("#/remote-{}", item.remote.id);
                Row::new()
                    .gap(2)
                    .class(pwt::css::AlignItems::Center)
                    .with_child(Fa::new(icon).fixed_width())
                    .with_child(html! { <a class="pdm-text-link" {href}>{&item.remote.id}</a> })
                    .into()
            })
            .sorter(|a: &RemoteEntry, b: &RemoteEntry| a.remote.id.cmp(&b.remote.id))
            .sort_order(true)
            .into(),
        DataTableColumn::new(tr!("Type"))
            .width("5rem")
            // the short product names, as in "Add PVE Remote" on the dashboard
            .render(|item: &RemoteEntry| html! { {remote_type_short_name(item.remote.ty)} })
            .sorter(|a: &RemoteEntry, b: &RemoteEntry| a.remote.ty.cmp(&b.remote.ty))
            .into(),
        DataTableColumn::new(tr!("Version"))
            .width("minmax(6rem, 8rem)")
            .render({
                let link = link.clone();
                move |item: &RemoteEntry| match &item.status {
                    Some(status) => {
                        let key = Key::from(item.remote.id.clone());
                        let on_details = link
                            .change_view_callback(move |_| Some(ViewState::Details(key.clone())));
                        render_versions(status, on_details)
                    }
                    None => html! {},
                }
            })
            .sorter(
                |a: &RemoteEntry, b: &RemoteEntry| match (entry_version(a), entry_version(b)) {
                    (Some(a), Some(b)) => compare_package_versions(a, b),
                    (a, b) => a.is_some().cmp(&b.is_some()),
                },
            )
            .into(),
        DataTableColumn::new(tr!("Nodes"))
            .width("minmax(5rem, 8rem)")
            .render(|item: &RemoteEntry| {
                let nodes = &item.remote.nodes;
                let count = nodes.len() as u64;
                let mut tip = Column::new();
                tip.add_children(nodes.iter().map(|n| {
                    let text = match n.fingerprint.clone() {
                        Some(fp) => format!("{} ({fp})", n.hostname),
                        None => n.hostname.to_string(),
                    };
                    html! {<div>{text}</div>}
                }));
                Tooltip::new(tr!("{n} node" | "{n} nodes" % count))
                    .rich_tip(tip)
                    .into()
            })
            .sorter(|a: &RemoteEntry, b: &RemoteEntry| {
                a.remote.nodes.len().cmp(&b.remote.nodes.len())
            })
            .into(),
        DataTableColumn::new(tr!("Last Collection"))
            .width("140px")
            .hidden(true)
            .render(|item: &RemoteEntry| match &item.status {
                Some(status) => render_last_collection(status),
                None => html! {},
            })
            .sorter(|a: &RemoteEntry, b: &RemoteEntry| {
                let last_collection = |item: &RemoteEntry| {
                    item.status
                        .as_ref()
                        .and_then(|s| s.collection.last_collection)
                };
                last_collection(a).cmp(&last_collection(b))
            })
            .into(),
    ];
    if configuration {
        columns.push(
            DataTableColumn::new(tr!("Auth ID"))
                .width("minmax(10rem, 18rem)")
                .render(|item: &RemoteEntry| html! { &item.remote.authid })
                .sorter(|a: &RemoteEntry, b: &RemoteEntry| a.remote.authid.cmp(&b.remote.authid))
                .into(),
        );
    }
    columns.push(
        // the status keeps room for its reason while the other columns shrink to their minimum
        DataTableColumn::new(tr!("Status"))
            .width("minmax(16rem, 1fr)")
            .render(move |item: &RemoteEntry| match &item.status {
                // a disabled remote is not queried, so it has no status of its own
                _ if item.remote.is_disabled() => {
                    render_connection(Fa::new("ban"), tr!("Disabled"), None)
                }
                Some(status) => {
                    let key = Key::from(item.remote.id.clone());
                    let on_details =
                        link.change_view_callback(move |_| Some(ViewState::Details(key.clone())));
                    render_status(status, on_details)
                }
                None => html! {},
            })
            .sorter(|a: &RemoteEntry, b: &RemoteEntry| status_severity(a).cmp(&status_severity(b)))
            .into(),
    );
    if catalog.subfolders(folder).next().is_some() {
        let scope = folder.map(str::to_owned);
        let catalog = catalog.clone();
        columns.insert(
            2,
            DataTableColumn::new(tr!("Folder"))
                .width("minmax(8rem, 14rem)")
                .render(move |entry: &RemoteEntry| {
                    let home = entry.remote.folder.as_deref();
                    let Some(home) = home.and_then(|path: &str| catalog.folder(path)) else {
                        return Html::default();
                    };
                    // the path below the folder of the page, empty for a remote filed in it
                    let path = match &scope {
                        None => home.path(),
                        Some(scope) => match folder_relative(scope, home.path()) {
                            Some(below) => below,
                            None => return Html::default(),
                        },
                    };
                    if home.openable() && !path.is_empty() {
                        let href = home.href();
                        let title = home.path().to_owned();
                        html! { <a class="pdm-text-link" {href} {title}>{path}</a> }
                    } else {
                        Html::default()
                    }
                })
                .into(),
        );
    }
    Rc::new(columns)
}

/// The connection state, with an action for the details of a state that needs explaining. The
/// details of any state open from the toolbar.
fn render_status(status: &RemoteStatusSummary, on_details: Callback<()>) -> Html {
    let (icon, text) = remote_status_display(&status.status);
    // the reason says more than the state, the column has room for it
    let text = match &status.collection.error {
        Some(error) if status.status != RemoteStatus::Good => error.clone(),
        _ => text,
    };
    let label = match status.same_cluster.len() {
        0 if status.status == RemoteStatus::Good => None,
        0 => Some(tr!("Details")),
        count => Some(tr!(
            "Same cluster as remote {0}" | "Same cluster as remotes {0}" % count,
            status.same_cluster.join(", ")
        )),
    };
    render_connection(Fa::from(icon), text, label.map(|label| (label, on_details)))
}

/// A connection state with the action for its details at the end of the column, so that the
/// actions line up. Without details the room of the action stays, so all rows keep their height.
fn render_connection(icon: Fa, text: String, details: Option<(String, Callback<()>)>) -> Html {
    let action: Html = match details {
        Some((label, on_details)) => details_action(label, None, on_details).into(),
        None => Container::from_tag("i")
            .class("pwt-action-icon")
            .style("visibility", "hidden")
            .into(),
    };

    Row::new()
        .gap(2)
        .class(pwt::css::AlignItems::Center)
        .with_child(icon)
        .with_child(
            Container::new()
                .class(pwt::css::Flex::Fill)
                .class("pwt-text-truncate")
                .attribute("title", text.clone())
                .with_child(text),
        )
        .with_child(action)
        .into()
}

/// The details of the connection to a remote: the checks its status is based on, as the dashboard
/// derives a status of its own, and the version of each node.
fn status_details(status: &RemoteStatusSummary, single_endpoint: bool) -> Vec<DetailsSection> {
    let result = match (&status.status, &status.collection.error) {
        (_, Some(_)) => tr!("The last metric collection failed."),
        (RemoteStatus::Good, None) => {
            tr!("The last metric collection succeeded and all endpoints are reachable.")
        }
        (RemoteStatus::Warning, None) => {
            tr!("The last metric collection succeeded, but some endpoints are unreachable.")
        }
        (RemoteStatus::Error, None) => tr!("No endpoint is reachable."),
        (RemoteStatus::Unknown, None) => {
            tr!("No metrics have been collected from this remote yet.")
        }
    };
    let last_collection = match status.collection.last_collection {
        Some(time) => {
            let age = (proxmox_time::epoch_i64() - time).max(0);
            tr!(
                "{0} ({1} ago)",
                render_epoch(time),
                format_duration_human(age as f64)
            )
        }
        None => tr!("Never"),
    };
    let mut sections = vec![
        DetailsSection::new(tr!("Connection"))
            .row(tr!("Result"), result)
            .optional_row(tr!("Error"), status.collection.error.clone())
            .row(tr!("Last successful metric collection"), last_collection)
            .optional_row(
                tr!("Same cluster as"),
                (!status.same_cluster.is_empty()).then(|| status.same_cluster.join(", ")),
            ),
    ];

    // The "Error" row of a remote with a single endpoint already says why it is unreachable. The
    // endpoints of a cluster can fail with the same text, which need not name the endpoint, so all
    // of them are listed.
    let endpoints: Vec<_> = status
        .unreachable_endpoints
        .iter()
        .filter(|endpoint| {
            !single_endpoint || status.collection.error.as_ref() != Some(&endpoint.error)
        })
        .collect();
    if !endpoints.is_empty() {
        let mut section = DetailsSection::new(tr!("Unreachable Endpoints"));
        for endpoint in endpoints {
            section = section.row(endpoint.hostname.clone(), endpoint.error.clone());
        }
        sections.push(section);
    }

    if !status.versions.is_empty() {
        let mut versions = DetailsSection::new(tr!("Versions"));
        for (node, version) in &status.versions {
            versions = versions.row(node.clone(), version.clone());
        }
        sections.push(versions);
    }

    sections
}

/// Severity rank for sorting, higher is worse. Unknown ranks above good, so that a remote without
/// collected data is not mistaken for one with a working connection.
fn status_severity(item: &RemoteEntry) -> u8 {
    match item.status.as_ref().map(|s| &s.status) {
        None => 0,
        Some(RemoteStatus::Good) => 1,
        Some(RemoteStatus::Unknown) => 2,
        Some(RemoteStatus::Warning) => 3,
        Some(RemoteStatus::Error) => 4,
    }
}

fn highest_version(versions: &BTreeMap<String, String>) -> Option<&str> {
    updates::highest_product_version(versions.values().map(String::as_str))
}

fn entry_version(item: &RemoteEntry) -> Option<&str> {
    highest_version(&item.status.as_ref()?.versions)
}

/// Renders the highest version of the nodes, marked if the nodes run different versions, with an
/// action to open the details, which list the version of each node.
fn render_versions(status: &RemoteStatusSummary, on_details: Callback<()>) -> Html {
    let summary = updates::summarize_product_versions(status.versions.values().map(String::as_str));
    let Some(highest) = summary.highest else {
        return html! {};
    };

    if summary.oldest.is_none() {
        return highest.into();
    }

    let label = tr!("The nodes run different versions");
    Row::new()
        .gap(2)
        .class(pwt::css::AlignItems::Center)
        .with_child(highest)
        .with_child(details_action(label, None, on_details))
        .into()
}

fn render_last_collection(status: &RemoteStatusSummary) -> Html {
    match status.collection.last_collection {
        Some(time) => {
            let age = (proxmox_time::epoch_i64() - time).max(0);
            Tooltip::new(tr!("{0} ago", format_duration_human(age as f64)))
                .tip(render_epoch(time))
                .into()
        }
        None => tr!("Never").into(),
    }
}

#[cfg(test)]
mod tests {
    use pdm_api_types::RemoteMetricCollectionStatus;
    use pdm_api_types::remotes::UnreachableEndpoint;

    use super::*;

    #[test]
    fn details_of_the_connection() {
        let endpoint = |hostname: &str| UnreachableEndpoint {
            hostname: hostname.to_string(),
            error: "connection refused".to_string(),
        };
        let status = RemoteStatusSummary {
            status: RemoteStatus::Warning,
            collection: RemoteMetricCollectionStatus {
                remote: "pve".to_string(),
                error: None,
                last_collection: None,
            },
            unreachable_endpoints: vec![endpoint("192.0.2.2")],
            versions: BTreeMap::from([
                ("node1".to_string(), "9.1.4".to_string()),
                ("node2".to_string(), "9.1.2".to_string()),
            ]),
            same_cluster: Vec::new(),
        };

        let sections = status_details(&status, false);
        let rows: Vec<Vec<(&str, &str)>> = sections
            .iter()
            .map(|section| {
                let rows = section.rows.iter();
                rows.map(|(label, value)| (label.as_str(), value.as_str()))
                    .collect()
            })
            .collect();
        assert_eq!(
            rows,
            [
                vec![
                    (
                        "Result",
                        "The last metric collection succeeded, but some endpoints are unreachable."
                    ),
                    ("Last successful metric collection", "Never"),
                ],
                vec![("192.0.2.2", "connection refused")],
                vec![("node1", "9.1.4"), ("node2", "9.1.2")],
            ]
        );

        // the error of a failed collection is a row of its own
        let failed = RemoteStatusSummary {
            status: RemoteStatus::Error,
            collection: RemoteMetricCollectionStatus {
                remote: "pve".to_string(),
                error: Some("timeout".to_string()),
                last_collection: None,
            },
            unreachable_endpoints: Vec::new(),
            versions: BTreeMap::new(),
            same_cluster: Vec::new(),
        };
        let sections = status_details(&failed, false);
        assert_eq!(sections.len(), 1);
        assert_eq!(
            sections[0].rows[..2],
            [
                (
                    "Result".to_string(),
                    "The last metric collection failed.".to_string()
                ),
                ("Error".to_string(), "timeout".to_string()),
            ]
        );

        // the error of the one endpoint of a remote is said once
        let refused = || Some("connection refused".to_string());
        let single = RemoteStatusSummary {
            collection: RemoteMetricCollectionStatus {
                remote: "pve".to_string(),
                error: refused(),
                last_collection: None,
            },
            unreachable_endpoints: vec![endpoint("192.0.2.2")],
            ..failed.clone()
        };
        let sections = status_details(&single, true);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].rows[1].1, "connection refused");
        // every unreachable endpoint of a cluster is listed, also with the text of the error row
        let cluster = RemoteStatusSummary {
            unreachable_endpoints: vec![endpoint("192.0.2.2"), endpoint("192.0.2.3")],
            ..single
        };
        let sections = status_details(&cluster, false);
        let rows = &sections[1].rows;
        assert_eq!(
            *rows,
            [
                ("192.0.2.2".to_string(), "connection refused".to_string()),
                ("192.0.2.3".to_string(), "connection refused".to_string()),
            ]
        );

        // the other remotes of the same cluster close the connection section
        let twice = RemoteStatusSummary {
            same_cluster: vec!["pve-b".to_string(), "pve-c".to_string()],
            ..cluster
        };
        let sections = status_details(&twice, false);
        assert_eq!(
            sections[0].rows.last(),
            Some(&("Same cluster as".to_string(), "pve-b, pve-c".to_string()))
        );
    }
}
