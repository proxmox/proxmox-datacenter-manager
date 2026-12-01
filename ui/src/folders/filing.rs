use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;

use anyhow::Error;
use pdm_api_types::PRIV_RESOURCE_MODIFY;
use pdm_api_types::folders::MAX_FOLDER_MOVE_REMOTES;
use pdm_client::{ConfigDigest, FileRemotes};
use proxmox_yew_comp::percent_encoding::percent_encode_component;
use proxmox_yew_comp::{AclContext, EditWindow, http_put};
use pwt::AsyncAbortGuard;
use pwt::css::AlignItems;
use pwt::prelude::*;
use pwt::state::{Selection, Store};
use pwt::widget::data_table::{
    DataTable, DataTableColumn, DataTableHeader, DataTableHeaderKeyboardEvent,
    DataTableHeaderRenderArgs, DataTableMouseEvent, MultiSelectMode, RowSelectionStatus,
    render_selection_indicator,
};
use pwt::widget::form::{
    DisplayField, FormContext, ManagedField, ManagedFieldContext, ManagedFieldMaster,
    ManagedFieldScopeExt, ManagedFieldState,
};
use pwt::widget::{
    ActionIcon, Container, Fa, FieldPosition, GridPicker, Row, Tooltip, error_message,
};
use pwt_macros::widget;
use serde_json::Value;
use wasm_bindgen::JsCast;
use yew::virtual_dom::Key;

use super::manager::{DIALOG_WIDTH, input_panel};
use super::review::{ReviewProps, Source, add_review, outdated, reviewed_acl_digest};
use super::{FolderCatalog, Placement, may_move_remote};
use crate::RemoteListCacheEntry;
use crate::renderer::{remote_icon, remote_type_short_name};

const REMOTES: &str = "remotes";

/// Whether `remote` can be filed into `folder`: it is not filed there and `acl` allows changing it.
fn is_candidate(remote: &RemoteListCacheEntry, acl: &AclContext, folder: &str) -> bool {
    remote.folder.as_deref() != Some(folder)
        && acl.check_privs(&["resource", &remote.id], PRIV_RESOURCE_MODIFY)
}

/// Whether `catalog` lists at least one remote to offer for `folder`.
pub(crate) fn has_filing_candidates(
    catalog: &FolderCatalog,
    acl: &AclContext,
    folder: &str,
) -> bool {
    catalog
        .remotes()
        .iter()
        .any(|r| is_candidate(r, acl, folder))
}

/// The remotes to offer for `folder`.
fn candidates(
    remotes: &[RemoteListCacheEntry],
    acl: &AclContext,
    folder: &str,
) -> Vec<RemoteListCacheEntry> {
    remotes
        .iter()
        .filter(|r| is_candidate(r, acl, folder))
        .cloned()
        .collect()
}

/// The `picked` remotes by their current home folder, the unfiled ones first.
fn sources(remotes: &[RemoteListCacheEntry], picked: &[String]) -> Vec<Source> {
    let mut homes: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for remote in remotes {
        if picked.contains(&remote.id) {
            let home = remote.folder.as_deref().unwrap_or_default();
            homes.entry(home).or_default().push(remote.id.clone());
        }
    }
    homes
        .into_iter()
        .map(|(folder, mut remotes)| {
            remotes.sort();
            Source {
                folder: folder.to_owned(),
                remotes,
            }
        })
        .collect()
}

/// The error to show for a move that failed. If the server refused the move as outdated, `reason`
/// keeps why, the catalog loads again, and the new count of `refusals` has the dialog load what it
/// reviews again.
fn refused(
    err: impl Into<Error>,
    catalog: &FolderCatalog,
    refusals: &UseStateHandle<u64>,
    reason: &UseStateHandle<Option<String>>,
) -> Error {
    let err = err.into();
    let outdated = outdated(&err);
    let shown = crate::shown_error(err);
    if outdated {
        reason.set(Some(shown.to_string()));
        catalog.refresh();
        refusals.set(**refusals + 1);
    }
    shown
}

type LoadedRemotes = Result<(Vec<RemoteListCacheEntry>, Option<ConfigDigest>), String>;

#[derive(Properties, PartialEq)]
struct AddExistingDialogProps {
    catalog: FolderCatalog,
    acl: AclContext,
    folder: AttrValue,
    done: Callback<()>,
}

#[function_component]
fn AddExistingDialog(props: &AddExistingDialogProps) -> Html {
    let loaded = use_state(|| None::<LoadedRemotes>);
    let reload_gen = use_state(|| 0u64);
    let notice = use_state(|| None::<String>);

    // If the catalog came from before Access.Modify was granted, its folder list can be incomplete
    // and its remote homes redacted; ask for a fresh admin poll before reviewing moves.
    let catalog_ready = props.catalog.is_complete();
    {
        let catalog = props.catalog.clone();
        use_effect_with(catalog_ready, move |ready| {
            if !*ready {
                catalog.refresh();
            }
        });
    }

    // Load a fresh remote listing directly for this dialog so the review always starts from
    // unredacted homes and a current `remotes-digest`, and re-fetches them on 409 Conflict.
    {
        let loaded = loaded.clone();
        use_effect_with((*reload_gen, catalog_ready), move |(_, ready)| {
            let guard = if *ready {
                let loaded = loaded.clone();
                Some(AsyncAbortGuard::spawn(async move {
                    let result = crate::pdm_client()
                        .list_remotes_with_digest(None)
                        .await
                        .map(|(mut remotes, digest)| {
                            remotes.sort_by(|a, b| a.id.cmp(&b.id));
                            let entries = remotes.iter().map(RemoteListCacheEntry::from).collect();
                            (entries, digest)
                        })
                        .map_err(|err| crate::shown_error(err).to_string());
                    loaded.set(Some(result));
                }))
            } else {
                loaded.set(None);
                None
            };
            move || drop(guard)
        });
    }

    let for_render = (
        props.catalog.clone(),
        props.acl.clone(),
        props.folder.to_string(),
        (*loaded).clone(),
        (*notice).clone(),
        *reload_gen,
    );
    let for_submit = (
        props.catalog.clone(),
        props.folder.to_string(),
        (*loaded).clone(),
        reload_gen.clone(),
        notice.clone(),
    );

    EditWindow::new(tr!("Add Existing Remotes"))
        .width(DIALOG_WIDTH)
        .on_done(props.done.clone())
        .renderer(move |form| {
            let (catalog, acl, folder, loaded, notice, reload) = &for_render;
            let ready = catalog.is_complete();
            let (remotes, loaded_all, load_error) = match (ready, loaded) {
                (true, Some(Ok((entries, _)))) => (
                    Rc::new(candidates(entries, acl, folder)),
                    Some(entries.as_slice()),
                    None,
                ),
                (true, Some(Err(err))) => (Rc::new(Vec::new()), None, Some(err.as_str())),
                _ => (Rc::new(Vec::new()), None, None),
            };
            let picked = form.read().get_field_value(REMOTES);
            let picked: Vec<String> = picked
                .and_then(|picked| serde_json::from_value(picked).ok())
                .unwrap_or_default();
            let sources = loaded_all
                .map(|entries| sources(entries, &picked))
                .unwrap_or_default();
            let active = !sources.is_empty() && ready && loaded_all.is_some();
            let mut panel = input_panel()
                .with_field(
                    tr!("Folder"),
                    DisplayField::new()
                        .key("folder")
                        .class("pdm-filing-value")
                        .value(folder.clone()),
                )
                .with_custom_child(RemotePicker::new(remotes).name(REMOTES).key(REMOTES));
            if let Some(err) = load_error {
                panel.add_custom_child(error_message(err).key("load-error"));
            } else if !ready || loaded.is_none() {
                panel.add_custom_child(html! {
                    <span key="catalog-status" class="pdm-filing-value">
                        {tr!("Loading remotes...")}
                    </span>
                });
            } else if let Some(indicator) = catalog.indicator() {
                panel.add_custom_child(html! { <span key="catalog-status">{indicator}</span> });
            }
            if let Some(msg) = notice {
                panel.add_custom_child(error_message(msg).key("reload-notice"));
            }
            let review = ReviewProps {
                sources,
                new: folder.clone(),
                show_remotes: true,
                active,
                reload: *reload,
            };
            add_review(&mut panel, || FieldPosition::Left, review);
            panel.into()
        })
        .on_submit(move |form: FormContext| {
            let (catalog, folder, loaded, reload_gen, notice) = for_submit.clone();
            async move {
                notice.set(None);
                anyhow::ensure!(catalog.is_complete(), tr!("Folder list not available"));
                let Some(Ok((_, remotes_digest))) = loaded else {
                    anyhow::bail!(tr!("Remote list not available"));
                };
                let remotes: Vec<String> = form
                    .read()
                    .get_field_value(REMOTES)
                    .and_then(|value| serde_json::from_value(value).ok())
                    .unwrap_or_default();
                crate::pdm_client()
                    .file_remotes(
                        &folder,
                        FileRemotes {
                            remotes: &remotes,
                            acl_digest: reviewed_acl_digest(&form),
                            remotes_digest,
                        },
                    )
                    .await
                    .map_err(|err| refused(err, &catalog, &reload_gen, &notice))?;
                catalog.refresh();
                Ok(())
            }
        })
        .into()
}

/// The dialog that files remotes into `folder`, picked from those outside of it.
pub(crate) fn add_existing_dialog(
    catalog: &FolderCatalog,
    acl: &AclContext,
    folder: &str,
    done: Callback<()>,
) -> Html {
    html! {
        <AddExistingDialog
            catalog={catalog.clone()}
            acl={acl.clone()}
            folder={AttrValue::from(folder.to_owned())}
            {done}
        />
    }
}

/// Where a move dialog takes its remote.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum MoveTarget {
    /// To the folder that the user picks, or out of its folder.
    Picked,
    /// Out of its folder.
    NoFolder,
}
#[derive(Properties, PartialEq)]
struct MoveDialogProps {
    catalog: FolderCatalog,
    acl: AclContext,
    remote: AttrValue,
    target: MoveTarget,
    done: Callback<()>,
}

#[function_component]
fn MoveDialog(props: &MoveDialogProps) -> Html {
    let reload_gen = use_state(|| 0u64);
    let notice = use_state(|| None::<String>);

    let home = Placement::RemoteHome
        .field(&props.catalog, &props.acl)
        .object(props.remote.as_str());
    let (home, title, submit) = match props.target {
        MoveTarget::Picked => (home, tr!("Move Remote"), tr!("Move")),
        MoveTarget::NoFolder => (home.fixed(""), tr!("Remove from Folder"), tr!("Remove")),
    };
    let url = format!(
        "/remotes/remote/{}",
        percent_encode_component(props.remote.as_str())
    );
    let for_load = home.clone();
    let for_submit = home.clone();
    let catalog = props.catalog.clone();
    let remote = props.remote.to_string();
    let notice_for_render = (*notice).clone();
    let notice_for_submit = notice.clone();
    let reload_for_submit = reload_gen.clone();

    EditWindow::new(title)
        .key(format!("move-{}", *reload_gen))
        .width(DIALOG_WIDTH)
        .submit_text(submit)
        // a picked folder needs to differ from the current one, a fixed target is the change
        .edit(props.target == MoveTarget::Picked)
        .on_done(props.done.clone())
        .loader((
            move |url| for_load.clone().load(url),
            format!("{url}/config"),
        ))
        .renderer(move |form| {
            let mut panel = input_panel().with_field(
                tr!("Remote"),
                DisplayField::new()
                    .key("remote")
                    .class("pdm-filing-value")
                    .value(remote.clone()),
            );
            home.add_to(&mut panel, form);
            if let Some(msg) = &notice_for_render {
                panel.add_custom_child(error_message(msg).key("reload-notice"));
            }
            home.add_review_to(&mut panel, form);
            panel.into()
        })
        .on_submit(move |form: FormContext| {
            let url = url.clone();
            let home = for_submit.clone();
            let catalog = catalog.clone();
            let notice = notice_for_submit.clone();
            let reload_gen = reload_for_submit.clone();
            async move {
                notice.set(None);
                let data = home.update(&form, form.get_submit_data(), &[])?;
                http_put::<()>(&url, Some(data))
                    .await
                    .map_err(|err| refused(err, &catalog, &reload_gen, &notice))?;
                catalog.refresh();
                Ok(())
            }
        })
        .into()
}

/// The dialog that moves `remote` to `target`.
pub(crate) fn move_dialog(
    catalog: &FolderCatalog,
    acl: &AclContext,
    remote: &str,
    target: MoveTarget,
    done: Callback<()>,
) -> Html {
    html! {
        <MoveDialog
            catalog={catalog.clone()}
            acl={acl.clone()}
            remote={AttrValue::from(remote.to_owned())}
            {target}
            {done}
        />
    }
}

#[derive(Properties, PartialEq)]
pub(crate) struct RemoteFolderProps {
    pub remote: AttrValue,
}

/// The home folder of a remote next to the title of its page: a link to the folder page, named by
/// the folder and labeled with its path. Who may file the remote can move it from there, also an
/// unfiled one while there are folders to move it to. Others get nothing for an unfiled remote, or
/// for one in a folder they may not read.
#[function_component]
pub(crate) fn RemoteFolder(props: &RemoteFolderProps) -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    let acl = use_context::<AclContext>();
    let moving = use_state(|| false);
    let Some(remote) = catalog.remotes().iter().find(|r| r.id == *props.remote) else {
        return Html::default();
    };
    let home = remote
        .folder
        .as_deref()
        .and_then(|path| catalog.folder(path))
        .filter(|f| f.openable());
    let acl = acl.filter(|acl| may_move_remote(&catalog, acl, &remote.id));
    let location = match (home, remote.folder.is_none(), &acl) {
        (Some(home), _, _) => Some(html! {
            <a
                class="pdm-text-link"
                href={home.href()}
                title={home.path().to_owned()}
                aria-label={home.path().to_owned()}
            >
                <i class="fa fa-folder" aria-hidden="true"/>
                {home.name()}
            </a>
        }),
        // Only show "No folder" for genuinely unfiled remotes, never when a filed remote's home
        // is absent or hidden from the catalog.
        (None, true, Some(_)) => {
            Some(html! { <span class="pdm-remote-unfiled">{tr!("No folder")}</span> })
        }
        (None, false, Some(_)) => None,
        (None, _, None) => return Html::default(),
    };
    let action = acl.as_ref().map(|_| {
        let moving = moving.clone();
        Tooltip::new(
            ActionIcon::new("fa fa-share")
                .tabindex(0)
                .aria_label(tr!("Move"))
                .on_activate(move |_| moving.set(true)),
        )
        .tip(tr!("Move"))
    });
    let dialog = acl.filter(|_| *moving).map(|acl| {
        let done = Callback::from(move |()| moving.set(false));
        move_dialog(&catalog, &acl, &remote.id, MoveTarget::Picked, done)
    });
    html! {
        <span class="pdm-remote-folder pwt-font-body-medium">
            {for location}
            {for action}
            {for dialog}
        </span>
    }
}

/// Explicit picked remote IDs kept independent of the table's current text filter so filtering
/// never adds hidden rows on "select all" or drops picked rows while they are filtered out.
#[derive(Default)]
struct PickerSelection {
    picked: BTreeSet<String>,
}

impl PickerSelection {
    fn is_empty(&self) -> bool {
        self.picked.is_empty()
    }

    fn contains(&self, id: &str) -> bool {
        self.picked.contains(id)
    }

    fn visible_status(&self, visible: &[String]) -> RowSelectionStatus {
        if visible.is_empty() {
            return RowSelectionStatus::Nothing;
        }
        let selected = visible
            .iter()
            .filter(|id| self.picked.contains(*id))
            .count();
        if selected == 0 {
            RowSelectionStatus::Nothing
        } else if selected == visible.len() {
            RowSelectionStatus::All
        } else {
            RowSelectionStatus::Some
        }
    }

    fn toggle_visible(&mut self, visible: &[String]) {
        if matches!(self.visible_status(visible), RowSelectionStatus::All) {
            for id in visible {
                self.picked.remove(id);
            }
        } else {
            self.picked.extend(visible.iter().cloned());
        }
    }

    /// Reconcile `picked` against the table's actual `selected` keys for the currently `visible`
    /// rows, leaving any filtered-out picks untouched.
    fn reconcile_visible(&mut self, visible: &[String], selected: &HashSet<String>) -> bool {
        let mut changed = false;
        for id in visible {
            if selected.contains(id) {
                changed |= self.picked.insert(id.clone());
            } else {
                changed |= self.picked.remove(id);
            }
        }
        changed
    }

    fn prune(&mut self, allowed: &HashSet<String>) -> bool {
        let before = self.picked.len();
        self.picked.retain(|id| allowed.contains(id));
        self.picked.len() != before
    }

    fn values(&self) -> Vec<String> {
        self.picked.iter().cloned().collect()
    }
}

fn validate_picked_remotes(value: &Value) -> Result<Value, Error> {
    let count = value.as_array().map_or(0, Vec::len);
    anyhow::ensure!(count > 0, tr!("No remote selected"));
    anyhow::ensure!(
        count <= MAX_FOLDER_MOVE_REMOTES,
        tr!("Select at most {0} remotes", MAX_FOLDER_MOVE_REMOTES)
    );
    Ok(value.clone())
}

/// A form field to pick remotes from a list, with the IDs of the picked ones as its value.
#[widget(comp = ManagedFieldMaster<RemotePickerField>, @input)]
#[derive(Clone, PartialEq, Properties)]
struct RemotePicker {
    remotes: Rc<Vec<RemoteListCacheEntry>>,
}

impl RemotePicker {
    fn new(remotes: Rc<Vec<RemoteListCacheEntry>>) -> Self {
        yew::props!(Self { remotes })
    }
}

struct RemotePickerField {
    state: ManagedFieldState,
    store: Store<RemoteListCacheEntry>,
    picked: PickerSelection,
    /// Shared with `DataTable` for visible rows so every native table gesture (click, Space,
    /// Shift-click, Shift+Arrow) updates one selection model, reconciled back into `picked`.
    selection: Selection,
    columns: Rc<Vec<DataTableHeader<RemoteListCacheEntry>>>,
}

pwt::impl_deref_mut_property!(RemotePickerField, state, ManagedFieldState);

enum PickerMsg {
    TableSelectionChanged,
    // Handled directly instead of DataTable's stock select-all because pwt sets `all_rows_chosen`
    // and would silently select hidden rows once the text filter is cleared.
    ToggleAll,
    FilterChanged,
}

impl RemotePickerField {
    fn visible_ids(&self) -> Vec<String> {
        self.store
            .filtered_data()
            .map(|(_, node)| node.record().id.clone())
            .collect()
    }

    fn sync_selection(&self) {
        let keys = self
            .visible_ids()
            .into_iter()
            .filter(|id| self.picked.contains(id))
            .map(Key::from)
            .collect();
        self.selection.bulk_select(keys);
    }

    fn push_value(&self, ctx: &ManagedFieldContext<Self>) {
        self.sync_selection();
        ctx.link().update_value(self.picked.values());
    }
}

impl ManagedField for RemotePickerField {
    type Message = PickerMsg;
    type Properties = RemotePicker;
    type ValidateClosure = ();

    fn create(ctx: &ManagedFieldContext<Self>) -> Self {
        let store =
            Store::with_extract_key(|remote: &RemoteListCacheEntry| Key::from(remote.id.clone()));
        store.set_data(ctx.props().remotes.to_vec());
        let selection = Selection::new()
            .multiselect(true)
            .on_select(ctx.link().callback(|_| PickerMsg::TableSelectionChanged));
        let columns = picker_columns(ctx.link().callback(|_| PickerMsg::ToggleAll));
        let none = Value::Array(Vec::new());
        Self {
            state: ManagedFieldState::new(none.clone(), none),
            store,
            picked: PickerSelection::default(),
            selection,
            columns,
        }
    }

    fn validation_args(_props: &Self::Properties) -> Self::ValidateClosure {}

    fn validator(_props: &Self::ValidateClosure, value: &Value) -> Result<Value, Error> {
        validate_picked_remotes(value)
    }

    fn update(&mut self, ctx: &ManagedFieldContext<Self>, msg: Self::Message) -> bool {
        match msg {
            PickerMsg::TableSelectionChanged => {
                let visible = self.visible_ids();
                let selected: HashSet<String> = self
                    .selection
                    .selected_keys()
                    .into_iter()
                    .map(|key| key.to_string())
                    .collect();
                if self.picked.reconcile_visible(&visible, &selected) {
                    ctx.link().update_value(self.picked.values());
                }
                false
            }
            PickerMsg::ToggleAll => {
                let visible = self.visible_ids();
                self.picked.toggle_visible(&visible);
                self.push_value(ctx);
                false
            }
            PickerMsg::FilterChanged => {
                self.sync_selection();
                false
            }
        }
    }

    fn changed(&mut self, ctx: &ManagedFieldContext<Self>, old: &Self::Properties) -> bool {
        let remotes = &ctx.props().remotes;
        if *remotes != old.remotes {
            self.store.set_data(remotes.to_vec());
            let listed: HashSet<String> = remotes.iter().map(|r| r.id.clone()).collect();
            if self.picked.prune(&listed) {
                self.push_value(ctx);
            } else {
                self.sync_selection();
            }
        }
        true
    }

    fn view(&self, ctx: &ManagedFieldContext<Self>) -> Html {
        // an empty selection only keeps the dialog from adding, one that is refused says why
        let refused = self
            .result
            .as_ref()
            .err()
            .filter(|_| !self.picked.is_empty());
        // Keep the filter input mounted even if a refresh reduces candidates to <= 10 so an active
        // filter can always be cleared, and prevent Enter in that input from submitting the dialog.
        Container::new()
            .onkeydown(|event: KeyboardEvent| {
                if pwt::dom::event_key(&event) == "Enter"
                    && event
                        .target()
                        .and_then(|target| target.dyn_into::<web_sys::HtmlInputElement>().ok())
                        .is_some()
                {
                    event.prevent_default();
                }
            })
            .with_child(
                GridPicker::new(
                    DataTable::new(self.columns.clone(), self.store.clone())
                        .multiselect_mode(MultiSelectMode::Simple)
                        .border(true)
                        .class("pdm-remote-picker")
                        .on_row_dblclick(|event: &mut DataTableMouseEvent| {
                            event.stop_propagation();
                        }),
                )
                .show_filter(true)
                .selection(self.selection.clone())
                .on_filter_change(ctx.link().callback(|_| PickerMsg::FilterChanged)),
            )
            .with_optional_child(refused.map(|reason| error_message(reason)))
            .into()
    }
}

fn picker_columns(on_toggle_all: Callback<()>) -> Rc<Vec<DataTableHeader<RemoteListCacheEntry>>> {
    let key_toggle_all = on_toggle_all.clone();
    Rc::new(vec![
        DataTableColumn::new("selection indicator")
            .width("max-content")
            .resizable(false)
            .show_menu(false)
            .render_header(move |args: &mut DataTableHeaderRenderArgs<_>| {
                let status = args.selection_status();
                let class = classes!(
                    "pwt-no-outline",
                    "fa",
                    "fa-fw",
                    match status {
                        RowSelectionStatus::Nothing => "fa-square-o",
                        RowSelectionStatus::Some => "fa-minus-square-o",
                        RowSelectionStatus::All => "fa-check-square-o",
                    },
                );
                let aria_checked = match status {
                    RowSelectionStatus::Nothing => "false",
                    RowSelectionStatus::Some => "mixed",
                    RowSelectionStatus::All => "true",
                };
                let onclick = on_toggle_all.reform(|_| ());
                let onkeydown = {
                    let on_toggle_all = on_toggle_all.clone();
                    Callback::from(move |event: KeyboardEvent| {
                        if matches!(pwt::dom::event_key(&event).as_str(), " " | "Enter") {
                            event.stop_propagation();
                            event.prevent_default();
                            on_toggle_all.emit(());
                        }
                    })
                };
                html! {
                    <i
                        {class}
                        {onclick}
                        {onkeydown}
                        tabindex="0"
                        role="checkbox"
                        aria-checked={aria_checked}
                        aria-label={tr!("Select all visible remotes")}
                    />
                }
            })
            .on_header_keydown(
                move |event: &mut DataTableHeaderKeyboardEvent<RemoteListCacheEntry>| {
                    if event.key() == " " {
                        event.stop_propagation();
                        event.prevent_default();
                        key_toggle_all.emit(());
                    }
                },
            )
            .render_cell(render_selection_indicator)
            .into(),
        DataTableColumn::new(tr!("Remote"))
            .flex(1)
            .render(|remote: &RemoteListCacheEntry| {
                let icon = remote_icon(remote.ty, remote.cluster);
                Row::new()
                    .gap(2)
                    .class(AlignItems::Center)
                    .with_child(Fa::new(icon).fixed_width())
                    .with_child(remote.id.clone())
                    .into()
            })
            .sorter(|a: &RemoteListCacheEntry, b: &RemoteListCacheEntry| a.id.cmp(&b.id))
            .sort_order(true)
            .into(),
        DataTableColumn::new(tr!("Type"))
            .width("5rem")
            .render(|remote: &RemoteListCacheEntry| html! { {remote_type_short_name(remote.ty)} })
            .sorter(|a: &RemoteListCacheEntry, b: &RemoteListCacheEntry| a.ty.cmp(&b.ty))
            .into(),
        DataTableColumn::new(tr!("Folder"))
            .flex(1)
            .render(|remote: &RemoteListCacheEntry| {
                remote.folder.clone().unwrap_or_default().into()
            })
            .sorter(|a: &RemoteListCacheEntry, b: &RemoteListCacheEntry| a.folder.cmp(&b.folder))
            .into(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::test_catalog;
    use serde_json::json;

    #[test]
    fn picked_remotes_are_reviewed_by_home_folder() {
        let catalog = test_catalog(json!({
            "folders": [
                {"folder": "eu", "ancestor-only": false},
                {"folder": "eu/at", "ancestor-only": false},
            ],
            "remotes": [
                {"id": "pve-b", "ty": "pve", "folder": "eu/at"},
                {"id": "pbs", "ty": "pbs"},
                {"id": "pve-a", "ty": "pve", "folder": "eu/at"},
                {"id": "other", "ty": "pve", "folder": "eu"},
            ],
        }));
        let picked = ["pve-a", "pve-b", "pbs", "gone"].map(String::from);
        let sources: Vec<_> = sources(catalog.remotes(), &picked)
            .into_iter()
            .map(|source| (source.folder, source.remotes.join(",")))
            .collect();
        let expected = [("", "pbs"), ("eu/at", "pve-a,pve-b")].map(|(f, r)| (f.into(), r.into()));
        assert_eq!(sources, expected);
    }

    #[test]
    fn picker_selection_reconciles_visible_without_dropping_hidden() {
        let mut selection = PickerSelection::default();
        // filter to two PVE remotes, select all visible, then clear filter to reveal PBS
        let pve_visible = vec!["pve-a".into(), "pve-b".into()];
        selection.toggle_visible(&pve_visible);
        assert_eq!(
            selection.visible_status(&pve_visible),
            RowSelectionStatus::All
        );

        let all_visible = vec!["pbs-1".into(), "pve-a".into(), "pve-b".into()];
        assert_eq!(selection.values(), ["pve-a", "pve-b"]);
        assert_eq!(
            selection.visible_status(&all_visible),
            RowSelectionStatus::Some
        );

        // range-select PBS while PVE remotes are filtered out: hidden PVE picks must survive
        let pbs_visible = vec!["pbs-1".into(), "pbs-2".into()];
        let table_selected = HashSet::from(["pbs-1".into(), "pbs-2".into()]);
        assert!(selection.reconcile_visible(&pbs_visible, &table_selected));
        assert_eq!(selection.values(), ["pbs-1", "pbs-2", "pve-a", "pve-b"]);

        // deselect pbs-2 in visible view
        let table_selected = HashSet::from(["pbs-1".into()]);
        assert!(selection.reconcile_visible(&pbs_visible, &table_selected));
        assert_eq!(selection.values(), ["pbs-1", "pve-a", "pve-b"]);

        // prune removes only remotes that ceased to be candidates
        let allowed = ["pbs-1".into(), "pve-b".into()].into();
        assert!(selection.prune(&allowed));
        assert_eq!(selection.values(), ["pbs-1", "pve-b"]);
    }

    #[test]
    fn picker_validator_rejects_empty_and_over_limit_batches() {
        assert!(validate_picked_remotes(&json!([])).is_err());
        let at_limit: Vec<String> = (0..MAX_FOLDER_MOVE_REMOTES)
            .map(|i| format!("r{i}"))
            .collect();
        assert!(validate_picked_remotes(&json!(at_limit)).is_ok());
        let over_limit: Vec<String> = (0..=MAX_FOLDER_MOVE_REMOTES)
            .map(|i| format!("r{i}"))
            .collect();
        let err = validate_picked_remotes(&json!(over_limit)).unwrap_err();
        assert!(err.to_string().contains("256"), "{err}");
    }
}
