use std::rc::Rc;

use anyhow::Error;
use pdm_api_types::folders::{
    DeletableFolderProperty, FOLDER_NAME_SCHEMA, FOLDER_PATH_SCHEMA, Folder, FolderListEntry,
    FolderUpdater, MAX_FOLDER_PATH_LEN, folder_acl_path, folder_can_have_subfolders,
};
use pdm_api_types::{
    AclListItem, PRIV_ACCESS_AUDIT, PROXMOX_SAFE_ID_REGEX, SINGLE_LINE_COMMENT_SCHEMA,
};
use pdm_client::ConfigDigest;
use proxmox_client::ApiResponseData;
use proxmox_yew_comp::{AclContext, EditWindow, SchemaValidation, http_get_full};
use pwt::AsyncAbortGuard;
use pwt::prelude::*;
use pwt::state::{Selection, Store};
use pwt::widget::data_table::{DataTable, DataTableColumn, DataTableMouseEvent};
use pwt::widget::form::{DisplayField, Field, FormContext};
use pwt::widget::{AlertDialog, Button, Column, ConfirmDialog, InputPanel, Toolbar, Tooltip};
use serde_json::{Value, json};
use yew::virtual_dom::Key;

use super::review::grant_line;
use super::{CatalogFolder, FolderCatalog, Placement, join_path};

const FOLDERS_URL: &str = "/config/folders";
pub(super) const DIALOG_WIDTH: &str = "min(52rem, 95vw)";

/// The form of the folder dialogs, with labels of a fixed width as in the other placement dialogs.
pub(super) fn input_panel() -> InputPanel {
    InputPanel::new()
        .padding(4)
        .width("auto")
        .label_width("10rem")
        .field_width("minmax(0, 1fr)")
}

fn comment_field() -> Field {
    Field::new()
        .name("comment")
        .schema(&SINGLE_LINE_COMMENT_SCHEMA)
}

/// A change needs the revision the user saw, so that it does not overwrite a concurrent one.
fn shown_digest(digest: Option<ConfigDigest>) -> Result<ConfigDigest, Error> {
    digest.ok_or_else(|| Error::msg(tr!("Reload the folder configuration and try again.")))
}

/// The revision of a loaded dialog.
fn form_digest(data: &Value) -> Result<ConfigDigest, Error> {
    shown_digest(
        data["digest"]
            .as_str()
            .map(|digest| digest.to_owned().into()),
    )
}

fn validate_new_name(catalog: &FolderCatalog, parent: &str, name: &str) -> Result<(), Error> {
    if !PROXMOX_SAFE_ID_REGEX.is_match(name) {
        anyhow::bail!(tr!(
            "Folder names must start with a letter, digit, or '_' and may only contain letters, digits, '_', '-', and '.'."
        ));
    }
    FOLDER_NAME_SCHEMA.parse_simple_value(name)?;
    let path = join_path(parent, name);
    if path.len() > MAX_FOLDER_PATH_LEN {
        let remaining =
            MAX_FOLDER_PATH_LEN.saturating_sub(parent.len() + usize::from(!parent.is_empty()));
        anyhow::bail!(tr!(
            "Full folder path exceeds {0} characters ({1} remaining for name)",
            MAX_FOLDER_PATH_LEN,
            remaining
        ));
    }
    // check remaining full-path constraints (such as maximum nesting depth)
    FOLDER_PATH_SCHEMA.parse_simple_value(&path)?;
    anyhow::ensure!(
        catalog.folder(&path).is_none(),
        tr!("Folder '{0}' already exists", path)
    );
    Ok(())
}

/// How the parent folder of a new folder is chosen.
pub(super) enum NewFolderParent {
    /// Let the user pick a parent, optionally preset to an initial path.
    Choose(Option<String>),
    /// Keep the parent fixed, for adding a subfolder from that folder's page.
    Fixed(String),
}

/// The dialog that adds a folder under `parent`.
pub(super) fn add_dialog(
    catalog: &FolderCatalog,
    acl: &AclContext,
    parent: NewFolderParent,
    done: Callback<()>,
) -> Html {
    let (parent, pick_parent) = match parent {
        NewFolderParent::Choose(parent) => (parent, true),
        NewFolderParent::Fixed(parent) => (Some(parent), false),
    };
    let placement = Placement::Parent.field(catalog, acl).editable(pick_parent);
    let for_render = catalog.clone();
    let catalog = catalog.clone();
    EditWindow::new(tr!("Add") + ": " + &tr!("Folder"))
        .width(DIALOG_WIDTH)
        // the loader would make it an edit dialog, with Update and Reset
        .edit(false)
        .on_done(done)
        // a new folder has no data of its own, only the revision of the configuration
        .loader((
            move |url: AttrValue| {
                let parent = parent.clone();
                async move {
                    let response = http_get_full::<Vec<FolderListEntry>>(&*url, None)
                        .await
                        .map_err(crate::shown_error)?;
                    Ok(ApiResponseData {
                        data: json!({ "parent": parent.unwrap_or_default() }),
                        attribs: response.attribs,
                    })
                }
            },
            FOLDERS_URL,
        ))
        .renderer(move |form| {
            let catalog = for_render.clone();
            // the name is checked again whenever the parent changes
            let parent = form.read().get_field_text("parent");
            let mut panel = input_panel().with_field(
                tr!("Name"),
                Field::new()
                    .name("name")
                    .required(true)
                    .submit(false)
                    .validate(move |name: &String| validate_new_name(&catalog, &parent, name)),
            );
            placement.add_to(&mut panel, form);
            panel.with_field(tr!("Comment"), comment_field()).into()
        })
        .on_submit(move |form: FormContext| {
            let catalog = catalog.clone();
            async move {
                let digest = form_digest(&form.get_submit_data())?;
                let read = |name| form.read().get_field_text(name);
                let folder = Folder {
                    path: join_path(&read("parent"), &read("name")),
                    comment: Some(read("comment")).filter(|comment| !comment.is_empty()),
                };
                crate::pdm_client()
                    .add_folder(&folder, Some(digest))
                    .await
                    .map_err(crate::shown_error)?;
                catalog.refresh();
                Ok(())
            }
        })
        .into()
}

/// The dialog that edits the comment of the folder at `path`.
pub(super) fn edit_dialog(catalog: &FolderCatalog, path: &str, done: Callback<()>) -> Html {
    let for_load = path.to_owned();
    let path = path.to_owned();
    let catalog = catalog.clone();
    EditWindow::new(tr!("Edit") + ": " + &tr!("Folder"))
        .width(DIALOG_WIDTH)
        .edit(true)
        .on_done(done)
        .loader((
            move |_: AttrValue| {
                let path = for_load.clone();
                async move {
                    let (folder, digest) = crate::pdm_client()
                        .read_folder(&path)
                        .await
                        .map_err(crate::shown_error)?;
                    Ok(ApiResponseData {
                        data: serde_json::to_value(folder)?,
                        attribs: digest
                            .map(|digest| ("digest".to_owned(), digest.into()))
                            .into_iter()
                            .collect(),
                    })
                }
            },
            FOLDERS_URL,
        ))
        .renderer(|_| {
            input_panel()
                .with_field(
                    tr!("Path"),
                    DisplayField::new().name("folder").submit(false),
                )
                .with_field(tr!("Comment"), comment_field())
                .into()
        })
        .on_submit(move |form: FormContext| {
            let path = path.clone();
            let catalog = catalog.clone();
            async move {
                let digest = form_digest(&form.get_submit_data())?;
                let comment = form.read().get_field_text("comment");
                let (comment, delete) = match comment.is_empty() {
                    true => (None, vec![DeletableFolderProperty::Comment]),
                    false => (Some(comment), Vec::new()),
                };
                let updater = FolderUpdater { comment };
                crate::pdm_client()
                    .update_folder(&path, &updater, &delete, Some(digest))
                    .await
                    .map_err(crate::shown_error)?;
                catalog.refresh();
                Ok(())
            }
        })
        .into()
}

/// Why a folder cannot be removed, in the order the server checks: it still has subfolders, holds
/// remotes, or is the source of Views, given as pairs of View and source folder.
fn removal_blocker(
    catalog: &FolderCatalog,
    folder: &CatalogFolder,
    sources: &[(String, String)],
) -> Option<String> {
    let subfolders = catalog.subfolders(Some(folder.path())).count() as u64;
    // without subfolders, these are the remotes filed in the folder itself
    let remotes = folder.remote_count() as u64;
    let views: Vec<_> = sources
        .iter()
        .filter(|(_, source)| source == folder.path())
        .map(|(view, _)| view.as_str())
        .collect();
    if subfolders > 0 {
        Some(tr!(
            "Contains {n} subfolder" | "Contains {n} subfolders" % subfolders
        ))
    } else if remotes > 0 {
        Some(tr!("Contains {n} remote" | "Contains {n} remotes" % remotes))
    } else if !views.is_empty() {
        Some(tr!(
            "Source of View {0}" | "Source of Views {0}" % views.len() as u64,
            views.join(", ")
        ))
    } else {
        None
    }
}

#[derive(Properties, PartialEq)]
struct GrantsProps {
    path: String,
}

/// The permissions that the removal of a folder removes with it.
#[function_component]
fn FolderGrants(props: &GrantsProps) -> Html {
    let acl = use_context::<AclContext>().expect("no ACL context");
    let audit = acl.check_privs(&["access", "acl"], PRIV_ACCESS_AUDIT);
    let grants = use_state(|| None::<Result<Vec<AclListItem>, String>>);
    {
        let grants = grants.clone();
        let path = folder_acl_path(&props.path);
        use_effect_with((path, audit), move |(path, audit)| {
            let path = path.clone();
            let guard = audit.then(|| {
                AsyncAbortGuard::spawn(async move {
                    let result = crate::pdm_client().read_acl(Some(&path), true).await;
                    grants.set(Some(
                        result
                            .map(|(entries, _)| entries)
                            .map_err(|e| crate::error_text(&e)),
                    ));
                })
            });
            move || drop(guard)
        });
    }
    let value: Html = match (audit, grants.as_ref()) {
        (false, _) => tr!("Not readable").into(),
        (true, None) => tr!("Loading...").into(),
        (true, Some(Err(e))) => tr!("Not available: {0}", e).into(),
        (true, Some(Ok(entries))) if entries.is_empty() => tr!("None").into(),
        (true, Some(Ok(entries))) => {
            let mut lines: Vec<_> = entries.iter().map(grant_line).collect();
            lines.sort();
            return Column::new()
                .gap(1)
                .with_child(tr!("This also removes the following permissions:"))
                .with_child(crate::renderer::lines(lines))
                .into();
        }
    };
    html! {
        <dl class="pdm-placement-review">
            <dt>{tr!("Removed Permissions")}</dt>
            <dd>{value}</dd>
        </dl>
    }
}

#[derive(Clone, PartialEq)]
enum Dialog {
    Add(Option<String>),
    Edit(String),
    Remove(String),
}

#[function_component]
pub(crate) fn FolderManager() -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    let acl = use_context::<AclContext>().expect("no ACL context");
    let current = use_state(|| None::<Dialog>);
    let error = use_state(|| None::<String>);
    let removal = use_mut_ref(|| None::<AsyncAbortGuard>);
    // the Views and their source folders, which block the removal of a folder
    let sources = use_state(Vec::<(String, String)>::new);
    {
        let sources = sources.clone();
        use_effect_with(catalog.clone(), move |_| {
            let guard = AsyncAbortGuard::spawn(async move {
                if let Ok(views) = crate::pdm_client().list_views().await {
                    let list = views
                        .into_iter()
                        .filter_map(|v| Some((v.id, v.source_folder?)));
                    sources.set(list.collect());
                }
            });
            move || drop(guard)
        });
    }
    let selected = use_state(|| None::<Key>);
    let selection = use_memo((), {
        let selected = selected.clone();
        move |_| Selection::new().on_select(move |s: Selection| selected.set(s.selected_key()))
    });
    let store = use_memo(catalog.clone(), |catalog| {
        let store = Store::with_extract_key(|f: &CatalogFolder| f.path().into());
        store.set_data(
            catalog
                .folders()
                .filter(|f| f.openable())
                .cloned()
                .collect(),
        );
        store
    });
    let columns = Rc::new(vec![
        DataTableColumn::new(tr!("Path"))
            .width("24rem")
            .render(|f: &CatalogFolder| {
                html! { <a class="pdm-text-link" href={f.href()}>{f.path()}</a> }
            })
            .into(),
        DataTableColumn::new(tr!("Remotes"))
            .width("7rem")
            .render(|f: &CatalogFolder| f.remote_count().into())
            .into(),
        DataTableColumn::new(tr!("Comment"))
            .flex(1)
            .render(|f: &CatalogFolder| f.comment().unwrap_or_default().into())
            .into(),
    ]);
    let open = |next: Option<Dialog>| {
        let current = current.clone();
        move |_| current.set(next.clone())
    };
    let close = {
        let current = current.clone();
        Callback::from(move |()| current.set(None))
    };
    let selected_folder = selected
        .as_ref()
        .and_then(|key| store.read().lookup_record(key).cloned());
    let ready = catalog.is_ready();
    let blocker = selected_folder
        .as_ref()
        .and_then(|f| removal_blocker(&catalog, f, &sources));
    let path = selected_folder.as_ref().map(|f| f.path().to_owned());
    // a new folder goes into the selected one, if that has room for a subfolder
    let parent = selected_folder
        .as_ref()
        .filter(|f| folder_can_have_subfolders(f.path()))
        .map(|f| f.path().to_owned());
    let toolbar = Toolbar::new()
        .class("pwt-border-bottom")
        .with_child(
            Button::new(tr!("Add"))
                .disabled(!ready)
                .on_activate(open(Some(Dialog::Add(parent)))),
        )
        .with_spacer()
        .with_child(
            Button::new(tr!("Edit"))
                .disabled(!ready || path.is_none())
                .on_activate(open(path.clone().map(Dialog::Edit))),
        )
        .with_child(
            Tooltip::new(
                Button::new(tr!("Remove"))
                    .disabled(!ready || path.is_none() || blocker.is_some())
                    .on_activate(open(path.clone().map(Dialog::Remove))),
            )
            .tip(blocker),
        )
        .with_flex_spacer()
        .with_optional_child(catalog.indicator())
        .with_child({
            let catalog = catalog.clone();
            Button::refresh(catalog.is_loading()).on_activate(move |_| catalog.refresh())
        });
    let dialog = current.as_ref().map(|dialog| match dialog {
        Dialog::Add(parent) => add_dialog(
            &catalog,
            &acl,
            NewFolderParent::Choose(parent.clone()),
            close.clone(),
        ),
        Dialog::Edit(path) => edit_dialog(&catalog, path, close.clone()),
        Dialog::Remove(path) => {
            let message = Column::new()
                .gap(2)
                .with_child(tr!("Remove folder '{0}' and its notes?", path))
                .with_child(html! { <FolderGrants path={path.clone()} /> });
            let path = path.clone();
            let catalog = catalog.clone();
            let error = error.clone();
            let removal = removal.clone();
            let mut confirm = ConfirmDialog::default()
                .dangerous(true)
                .on_close(close.clone())
                .on_confirm(move |_| {
                    let path = path.clone();
                    let catalog = catalog.clone();
                    let error = error.clone();
                    // the revision of the list the removal was chosen from
                    let digest = catalog.digest().cloned();
                    *removal.borrow_mut() = Some(AsyncAbortGuard::spawn(async move {
                        let result = match shown_digest(digest) {
                            Ok(digest) => crate::pdm_client()
                                .delete_folder(&path, Some(digest))
                                .await
                                .map_err(Error::from),
                            Err(err) => Err(err),
                        };
                        if let Err(err) = result {
                            error.set(Some(crate::error_text(&err)));
                        }
                        catalog.refresh();
                    }));
                });
            confirm.set_confirm_message(message);
            confirm.into()
        }
    });
    let alert = error.as_ref().map(|message| {
        let error = error.clone();
        AlertDialog::new(message.clone())
            .title(tr!("Error"))
            .on_close(move |_| error.set(None))
    });
    Column::new()
        .class(pwt::css::FlexFit)
        .with_child(toolbar)
        .with_child(
            DataTable::new(columns, (*store).clone())
                .selection((*selection).clone())
                .class(pwt::css::FlexFit)
                .on_row_dblclick({
                    let current = current.clone();
                    move |event: &mut DataTableMouseEvent| {
                        if ready {
                            current.set(Some(Dialog::Edit(event.record_key.to_string())));
                        }
                    }
                }),
        )
        .with_optional_child(dialog)
        .with_optional_child(alert)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::test_catalog;

    #[test]
    fn a_new_name_is_checked_with_its_parent() {
        let catalog = test_catalog(json!({
            "folders": [
                {"folder": "eu", "ancestor-only": false},
                {"folder": "eu/at", "ancestor-only": false},
            ],
            "remotes": [],
        }));
        assert!(validate_new_name(&catalog, "eu", "at").is_err());
        assert!(validate_new_name(&catalog, "", "at").is_ok());
        assert!(validate_new_name(&catalog, "eu", "-at").is_err());
        let long = "a".repeat(64);
        assert!(validate_new_name(&catalog, "", &long).is_ok());
        let err = validate_new_name(&catalog, &long, &long).unwrap_err();
        assert!(
            err.to_string().contains("55 remaining for name"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn removal_blockers_follow_the_server_order() {
        let catalog = test_catalog(json!({
            "folders": [
                {"folder": "eu", "ancestor-only": false},
                {"folder": "eu/at", "ancestor-only": false},
                {"folder": "eu/at/vie", "ancestor-only": false},
            ],
            "remotes": [{"id": "pve", "ty": "pve", "folder": "eu/at/vie"}],
        }));
        let sources = [("ops".to_owned(), "eu/at/vie".to_owned())];
        let blocker = |path| removal_blocker(&catalog, catalog.folder(path).unwrap(), &sources);
        assert_eq!(blocker("eu/at").as_deref(), Some("Contains 1 subfolder"));
        assert_eq!(blocker("eu/at/vie").as_deref(), Some("Contains 1 remote"));
        let catalog = test_catalog(json!({
            "folders": [{"folder": "eu", "ancestor-only": false}],
            "remotes": [],
        }));
        let folder = catalog.folder("eu").unwrap();
        assert_eq!(removal_blocker(&catalog, folder, &[]), None);
        let sources = [("ops".to_owned(), "eu".to_owned())];
        assert_eq!(
            removal_blocker(&catalog, folder, &sources).as_deref(),
            Some("Source of View ops")
        );
    }
}
