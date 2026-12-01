use anyhow::Error;
use pdm_api_types::PRIV_ACCESS_MODIFY;
use pdm_api_types::folders::MAX_FOLDER_DEPTH;
use proxmox_client::ApiResponseData;
use proxmox_yew_comp::AclContext;
use proxmox_yew_comp::form::delete_empty_values;
use pwt::prelude::*;
use pwt::widget::form::{Combobox, FormContext, Hidden};
use pwt::widget::{FieldPosition, InputPanel};
use serde_json::Value;

use super::FolderCatalog;
use super::review::MoveReview;

// A redacted placement and an unset one can have identical config responses. Clearing either
// requires a separate choice, not just saving another field in the dialog.
const KEEP: &str = ":unchanged";
const ORIGINAL: &str = "original-placement";
/// The revision of the permissions that the review of a move shows.
pub(super) const ACL_DIGEST: &str = "acl-digest";
/// Counts the reloads of the review that the server asked for.
const RELOAD: &str = "review-reload";

/// What a placement field places, which decides the name of its form field and the folders it
/// offers. The field of a remote's home or a View's source is the config property, the parent of a
/// new folder only a form field.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Placement {
    Parent,
    RemoteHome,
    ViewSource,
}

impl Placement {
    fn field_name(self) -> &'static str {
        match self {
            Self::Parent => "parent",
            Self::RemoteHome => "folder",
            Self::ViewSource => "source-folder",
        }
    }

    fn label(self) -> String {
        match self {
            Self::Parent => tr!("Parent Folder"),
            Self::RemoteHome => tr!("Folder"),
            Self::ViewSource => tr!("Source Folder"),
        }
    }

    fn empty(self) -> String {
        match self {
            Self::Parent => tr!("Top level"),
            Self::RemoteHome => tr!("No folder"),
            Self::ViewSource => tr!("All folders and unfiled remotes"),
        }
    }

    /// The field for this placement in a dialog. Access administrators may change any placement
    /// and see every folder.
    pub(crate) fn field(self, catalog: &FolderCatalog, acl: &AclContext) -> PlacementField {
        let admin = acl.check_privs(&["access", "acl"], PRIV_ACCESS_MODIFY);
        PlacementField {
            kind: self,
            catalog: catalog.clone(),
            object: None,
            preset: None,
            editable: admin,
            sees_all: admin,
            large: false,
        }
    }

    /// The folders to offer, a parent only with room for a subfolder.
    fn destinations(self, catalog: &FolderCatalog) -> Vec<AttrValue> {
        catalog
            .folders()
            .filter(|f| f.openable())
            .filter(|f| self != Self::Parent || f.depth() < MAX_FOLDER_DEPTH)
            .map(|f| f.path().to_owned().into())
            .collect()
    }

    fn prepare(self, data: &mut Value, catalog: &FolderCatalog, sees_all: bool) {
        let name = self.field_name();
        let current = match data[name].as_str() {
            Some(path) if catalog.openable(path) => path,
            None if sees_all => "",
            _ => KEEP,
        }
        .to_owned();
        data[name] = current.clone().into();
        data[ORIGINAL] = current.into();
    }

    fn update_values(
        self,
        mut data: Value,
        changed: bool,
        original: &str,
        deletable: &[&str],
    ) -> Result<Value, Error> {
        let name = self.field_name();
        let mut deletable = deletable.to_vec();
        if changed
            && data[name]
                .as_str()
                .is_some_and(|v| v != original && v != KEEP)
        {
            anyhow::ensure!(
                data["digest"].is_string(),
                tr!("Reload the configuration before changing the location.")
            );
            deletable.push(name);
        } else {
            let data = data.as_object_mut().unwrap();
            data.remove(name);
            data.remove(ACL_DIGEST);
        }
        Ok(delete_empty_values(&data, &deletable, true))
    }
}

/// A placement field of an edit dialog, with the catalog it offers and what the caller may do.
#[derive(Clone)]
pub(crate) struct PlacementField {
    kind: Placement,
    catalog: FolderCatalog,
    /// The placed object when editing one, `None` while creating it.
    object: Option<String>,
    /// The folder a new object starts in.
    preset: Option<String>,
    editable: bool,
    sees_all: bool,
    large: bool,
}

impl PlacementField {
    /// Edit the placement of the existing object `id`.
    pub(crate) fn object(mut self, id: impl Into<String>) -> Self {
        self.object = Some(id.into());
        self
    }

    /// Start a new object in `folder`, for a dialog opened from the page of that folder.
    pub(crate) fn preset(mut self, folder: Option<String>) -> Self {
        self.preset = folder;
        self
    }

    /// Whether the caller may change the placement, by default only access administrators.
    pub(crate) fn editable(mut self, editable: bool) -> Self {
        self.editable = editable;
        self
    }

    /// Span both columns of a two-column panel.
    pub(crate) fn large(mut self) -> Self {
        self.large = true;
        self
    }

    /// Load the object for the dialog. A placement the caller cannot see stays unchanged unless
    /// replaced or cleared explicitly.
    pub(crate) async fn load(self, url: AttrValue) -> Result<ApiResponseData<Value>, Error> {
        let mut response = proxmox_yew_comp::http_get_full(&*url, None)
            .await
            .map_err(crate::shown_error)?;
        self.kind
            .prepare(&mut response.data, &self.catalog, self.sees_all);
        Ok(response)
    }

    /// The original and the chosen placement in `form`, and whether they differ.
    fn choice(&self, form: &FormContext) -> (String, String, bool) {
        let original = form.read().get_field_text(ORIGINAL);
        let new = form.read().get_field_text(self.kind.field_name());
        let changed = original != new && new != KEEP;
        (original, new, changed)
    }

    /// Whether a move changes what the object inherits, which only a remote does, and the caller
    /// may move the existing object.
    fn reviewed(&self) -> bool {
        self.kind == Placement::RemoteHome && self.editable && self.object.is_some()
    }

    /// Whether `form` moves the edited object, which the dialog then reviews.
    fn moves(&self, form: &FormContext) -> bool {
        let (_, _, changed) = self.choice(form);
        changed && self.catalog.is_ready() && self.reviewed()
    }

    pub(crate) fn add_to(&self, panel: &mut InputPanel, form: &FormContext) {
        let kind = self.kind;
        let (original, _, changed) = self.choice(form);
        let mut choices = kind.destinations(&self.catalog);
        choices.insert(0, "".into());
        if original == KEEP {
            choices.insert(0, KEEP.into());
        }
        let fresh = self.catalog.is_ready();
        let catalog = self.catalog.clone();
        panel.add_field_with_options(
            self.position(),
            false,
            false,
            kind.label(),
            Combobox::new()
                .items(choices.into())
                .name(kind.field_name())
                .default(self.preset.clone().map(AttrValue::from))
                .placeholder(kind.empty())
                .render_value(move |key: &AttrValue| match key.as_str() {
                    "" => kind.empty().into(),
                    KEEP => tr!("Unchanged").into(),
                    path if catalog.openable(path) => path.to_owned().into(),
                    _ => tr!("Not readable").into(),
                })
                .force_selection(true)
                .validate(move |_: &(String, pwt::state::Store<AttrValue>)| {
                    anyhow::ensure!(fresh || !changed, tr!("Folder list not available"));
                    Ok(())
                })
                .submit_empty(self.object.is_some())
                .disabled(!self.editable || (!fresh && !changed)),
        );
        if let Some(indicator) = self.catalog.indicator() {
            let indicator = html! { <span key="placement-status">{indicator}</span> };
            panel.add_custom_child_with_options(self.position(), false, false, indicator);
        }
        if self.object.is_none() {
            return;
        }
        // hidden children take no row, so the form keeps its spacing
        panel.add_custom_child_with_options(
            self.position(),
            false,
            true,
            Hidden::new()
                .key("placement-original")
                .name(ORIGINAL)
                .submit(false),
        );
    }

    /// The review of a move, to add after the other fields of the dialog. It puts the revision
    /// of the permissions it shows into the form, against which the server checks the move.
    pub(crate) fn add_review_to(&self, panel: &mut InputPanel, form: &FormContext) {
        if !self.reviewed() {
            return;
        }
        let (old, new, _) = self.choice(form);
        let active = self.moves(form);
        let reload = form.read().get_field_text(RELOAD);
        let review = html! { <MoveReview key="placement-review" {old} {new} {active} {reload} /> };
        panel.add_custom_child_with_options(self.position(), false, !active, review);
        for (key, name, submit) in [
            ("review-reload", RELOAD, false),
            ("acl-digest", ACL_DIGEST, true),
        ] {
            let field = Hidden::new().key(key).name(name).submit(submit);
            panel.add_custom_child_with_options(self.position(), false, true, field);
        }
    }

    /// Show the review again with the current permissions, after the server refused a move
    /// because they changed since the review loaded them.
    pub(crate) fn reload_review(&self, form: &FormContext, err: &Error) {
        let conflict = err.chain().any(|cause| {
            matches!(
                cause.downcast_ref(),
                Some(proxmox_client::Error::Api(status, _)) if *status == http::StatusCode::CONFLICT
            )
        });
        if self.moves(form) && conflict {
            let mut form = form.write();
            let reload = form.get_field_text(RELOAD).parse::<u64>().unwrap_or(0) + 1;
            form.set_field_value(RELOAD, reload.to_string().into());
            form.set_field_value(ACL_DIGEST, "".into());
        }
    }

    fn position(&self) -> FieldPosition {
        match self.large {
            true => FieldPosition::Large,
            false => FieldPosition::Left,
        }
    }

    /// The parameters to save, with the placement only if the caller changed it.
    pub(crate) fn update(
        &self,
        form: &FormContext,
        data: Value,
        deletable: &[&str],
    ) -> Result<Value, Error> {
        let original = form.read().get_field_text(ORIGINAL);
        let changed =
            self.editable && form.read().is_field_dirty(self.kind.field_name()) == Some(true);
        anyhow::ensure!(
            !changed || self.catalog.is_ready(),
            tr!("Folder list not available")
        );
        self.kind.update_values(data, changed, &original, deletable)
    }
}

#[derive(Properties, PartialEq)]
pub(crate) struct PathProps {
    pub path: Option<String>,
}

/// The path of a folder the caller may read, or nothing.
#[function_component]
pub(crate) fn FolderPath(props: &PathProps) -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    let path = props.path.clone().filter(|path| catalog.openable(path));
    html! { {path.unwrap_or_default()} }
}

#[derive(Properties, PartialEq)]
pub(crate) struct RemoteFolderProps {
    pub remote: AttrValue,
}

/// A link to the page of a remote's home folder, named by the folder and labeled with its path, or
/// nothing if the remote is unfiled or the caller may not read its folder.
#[function_component]
pub(crate) fn RemoteFolder(props: &RemoteFolderProps) -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    let remote = catalog.remotes().iter().find(|r| r.id == *props.remote);
    let home = remote
        .and_then(|r| r.folder.as_deref())
        .and_then(|path| catalog.folder(path))
        .filter(|f| f.openable());
    let Some(home) = home else {
        return Html::default();
    };
    html! {
        <a
            class="pdm-text-link pdm-remote-folder pwt-font-body-medium"
            href={home.href()}
            title={home.path().to_owned()}
            aria-label={home.path().to_owned()}
        >
            <i class="fa fa-folder" aria-hidden="true"/>
            {home.name()}
        </a>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::test_catalog;
    use serde_json::json;

    fn catalog() -> FolderCatalog {
        test_catalog(json!({
            "folders": [
                {"folder": "world", "ancestor-only": false},
                {"folder": "eu", "ancestor-only": true},
                {"folder": "eu/at", "ancestor-only": false},
                {"folder": "eu/at/vie", "ancestor-only": false},
            ],
            "remotes": [],
        }))
    }

    #[test]
    fn parent_choices_leave_room_for_a_subfolder_and_exclude_stubs() {
        let catalog = catalog();
        let choices = |kind: Placement| {
            kind.destinations(&catalog)
                .into_iter()
                .map(|path| path.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(choices(Placement::Parent), ["eu/at", "world"]);
        let all = ["eu/at", "eu/at/vie", "world"];
        assert_eq!(choices(Placement::RemoteHome), all);
        assert_eq!(choices(Placement::ViewSource), all);
    }

    #[test]
    fn undisclosed_current_source_is_not_form_data_or_an_implicit_delete() {
        let kind = Placement::ViewSource;
        let mut record = json!({"source-folder": "secret"});
        kind.prepare(&mut record, &catalog(), false);
        assert!(!record.to_string().contains("secret"));
        assert_eq!(record[kind.field_name()], KEEP);
        assert!(!catalog().openable("secret"));
        assert!(!catalog().openable("eu"));
        let update = |value: &str, changed| {
            kind.update_values(
                json!({"source-folder": value, "digest": "abc"}),
                changed,
                KEEP,
                &[],
            )
            .unwrap()
        };
        assert_eq!(update(KEEP, false), json!({"digest": "abc"}));
        assert_eq!(
            update("", true),
            json!({"digest": "abc", "delete": ["source-folder"]})
        );
        assert_eq!(
            update("eu/at/vie", true),
            json!({"digest": "abc", "source-folder": "eu/at/vie"})
        );
        assert_eq!(update("eu/at/vie", false), json!({"digest": "abc"}));
        for (sees_all, expected) in [(true, ""), (false, KEEP)] {
            let mut redacted = json!({});
            kind.prepare(&mut redacted, &catalog(), sees_all);
            assert_eq!(redacted[kind.field_name()], expected);
        }
        assert!(
            kind.update_values(json!({"source-folder": "eu/at/vie"}), true, KEEP, &[])
                .is_err()
        );
    }
}
