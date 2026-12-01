use std::collections::BTreeSet;

use pdm_api_types::folders::folder_acl_path;
use pdm_api_types::{AclListItem, PRIV_ACCESS_AUDIT, PRIV_RESOURCE_AUDIT, ROLE_NAME_NO_ACCESS};
use pdm_client::ConfigDigest;
use proxmox_yew_comp::AclContext;
use pwt::AsyncAbortGuard;
use pwt::css::{AlignItems, Display};
use pwt::prelude::*;
use pwt::widget::form::{Checkbox, FormContext, Hidden};
use pwt::widget::{Column, Container, FieldPosition, InputPanel, Row};
use serde_json::Value;

use super::FolderCatalog;

const CONFIRM: &str = "confirm-move";
/// The revision of the permissions that the review of a move shows.
pub(super) const ACL_DIGEST: &str = "acl-digest";
/// Counts the reloads of the review that the server asked for.
pub(super) const RELOAD: &str = "review-reload";

/// The remotes of a move that share a home folder.
#[derive(Clone, PartialEq)]
pub(super) struct Source {
    /// The current home folder, empty for unfiled remotes.
    pub folder: String,
    pub remotes: Vec<String>,
}

#[derive(Properties, PartialEq)]
pub(super) struct ReviewProps {
    /// The remotes to move, by their current home folder.
    pub sources: Vec<Source>,
    /// The chosen home folder, empty to unfile the remotes.
    pub new: String,
    /// Whether to list the selected remotes even when all come from one folder.
    #[prop_or_default]
    pub show_remotes: bool,
    /// Whether the dialog changes the placement, which shows the review.
    pub active: bool,
    /// How often the server refused the move as outdated, after which the review loads the
    /// permissions again.
    #[prop_or_default]
    pub reload: u64,
}

/// Add the review of a move to the form of a dialog, after its fields, at `position`. The review
/// puts the revision of the permissions it shows into the form, against which the server checks
/// the move.
pub(super) fn add_review(
    panel: &mut InputPanel,
    position: impl Fn() -> FieldPosition,
    review: ReviewProps,
) {
    let active = review.active;
    let review = html! { <MoveReview key="placement-review" ..review /> };
    panel.add_custom_child_with_options(position(), false, !active, review);
    // Keep the helper field disabled while no move is active so opening a dialog without changes
    // yet does not mark the form dirty.
    let digest = Hidden::new()
        .key("acl-digest")
        .name(ACL_DIGEST)
        .disabled(!active)
        .default(Value::String(String::new()));
    panel.add_custom_child_with_options(position(), false, true, digest);
}

/// The ACL revision that the review loaded into `form`, if any.
pub(super) fn reviewed_acl_digest(form: &FormContext) -> Option<ConfigDigest> {
    let digest = form.read().get_field_text(ACL_DIGEST);
    (!digest.is_empty()).then(|| digest.into())
}

/// Whether the server refused a move because the permissions or the remotes changed since the
/// review of the move loaded them.
pub(super) fn outdated(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref(),
            Some(proxmox_client::Error::Api(status, _)) if *status == http::StatusCode::CONFLICT
        )
    })
}

/// Show the review again with the current permissions, if the server refused a move because the
/// configuration changed since the review loaded.
pub(super) fn reload_review(form: &FormContext, err: &anyhow::Error) {
    if outdated(err) {
        let mut form = form.write();
        let reload = form.get_field_text(RELOAD).parse::<u64>().unwrap_or(0) + 1;
        form.set_field_value(RELOAD, reload.to_string().into());
        form.set_field_value(ACL_DIGEST, "".into());
    }
}

/// The paths of the folders a remote filed in `path` inherits from, or `None` if not known.
fn inherited_from<'a>(catalog: &'a FolderCatalog, path: &str) -> Option<BTreeSet<&'a str>> {
    if path.is_empty() {
        return Some(BTreeSet::new());
    }
    catalog.folder(path).map(|f| f.ancestry().collect())
}

/// A permission entry as one line: who and the role.
pub(super) fn grant_line(entry: &AclListItem) -> String {
    format!("{} · {}", entry.ugid, entry.roleid)
}

/// The propagating entries on the folders at `paths`, which a remote below them inherits. A
/// NoAccess entry comes first: the one a move leaves can restore access that it denied.
fn grants_on(entries: &[AclListItem], paths: &BTreeSet<&str>) -> Vec<String> {
    let acl_paths: BTreeSet<_> = paths.iter().map(|path| folder_acl_path(path)).collect();
    let mut matched: Vec<_> = entries
        .iter()
        .filter(|e| e.propagate && acl_paths.contains(&e.path))
        .map(|e| {
            let line = format!("{} · {}", grant_line(e), e.path);
            (e.roleid != ROLE_NAME_NO_ACCESS, line)
        })
        .collect();
    matched.sort();
    matched.into_iter().map(|(_, line)| line).collect()
}

/// The entries on the folders that a move leaves and enters, which the remote stops and starts
/// inheriting. Entries on other paths can override them.
#[derive(Debug, PartialEq)]
enum Inheritance<'a> {
    Known {
        lost: Vec<String>,
        gained: Vec<String>,
    },
    NotReadable,
    Loading,
    Unavailable(&'a str),
}

impl Inheritance<'_> {
    fn needs_confirmation(&self) -> bool {
        !matches!(self, Self::Known { lost, gained } if lost.is_empty() && gained.is_empty())
    }

    fn render(&self) -> Html {
        match self {
            Self::Known { lost, gained } if lost.is_empty() && gained.is_empty() => {
                let check =
                    html! { <i class="fa fa-fw fa-check pwt-color-success" aria-hidden="true"/> };
                icon_line(check, tr!("Unchanged"))
            }
            Self::Known { lost, gained } => {
                let change = |icon: &'static str, label: String, grant: &String| {
                    let icon = html! {
                        <i
                            class={classes!("fa", "fa-fw", icon)}
                            role="img"
                            aria-label={label.clone()}
                            title={label}
                        />
                    };
                    icon_line(icon, grant.clone())
                };
                let lost = lost.iter().map(|grant| {
                    change(
                        "fa-minus-circle pwt-color-warning",
                        tr!("No longer inherited"),
                        grant,
                    )
                });
                let gained = gained
                    .iter()
                    .map(|grant| change("fa-plus-circle", tr!("Newly inherited"), grant));
                Column::new().children(lost.chain(gained)).into()
            }
            Self::NotReadable => tr!("Not readable").into(),
            Self::Loading => tr!("Loading...").into(),
            Self::Unavailable(e) => tr!("Not available: {0}", e).into(),
        }
    }
}

fn icon_line(icon: Html, text: String) -> Html {
    Row::new()
        .gap(2)
        .class(AlignItems::Baseline)
        .with_child(icon)
        .with_child(text)
        .into()
}

/// The grants a move changes, from the folders it leaves and the folders it enters.
fn inheritance<'a>(
    difference: Option<(&BTreeSet<&str>, &BTreeSet<&str>)>,
    audit: bool,
    grants: Option<&'a Result<Vec<AclListItem>, String>>,
) -> Inheritance<'a> {
    match (difference, audit, grants) {
        (Some((left, entered)), _, _) if left.is_empty() && entered.is_empty() => {
            Inheritance::Known {
                lost: Vec::new(),
                gained: Vec::new(),
            }
        }
        (None, _, _) | (_, false, _) => Inheritance::NotReadable,
        (_, _, None) => Inheritance::Loading,
        (_, _, Some(Err(e))) => Inheritance::Unavailable(e),
        (Some((left, entered)), true, Some(Ok(entries))) => Inheritance::Known {
            lost: grants_on(entries, left),
            gained: grants_on(entries, entered),
        },
    }
}

/// `text` cut to one line, with all of `list` in the tooltip.
fn list_line(text: String, list: String) -> Html {
    html! { <div class="pwt-text-truncate" title={list}>{text}</div> }
}

/// Load something for the review, again when `key` changes.
#[hook]
fn use_review_load<K, T, F>(key: K, load: impl Fn() -> F + 'static) -> UseStateHandle<Option<T>>
where
    K: PartialEq + Clone + 'static,
    T: 'static,
    F: std::future::Future<Output = Option<T>> + 'static,
{
    let state = use_state(|| None);
    {
        let state = state.clone();
        use_effect_with(key, move |_| {
            state.set(None);
            let guard = AsyncAbortGuard::spawn(async move { state.set(load().await) });
            move || drop(guard)
        });
    }
    state
}

/// The old and new home folder of the remotes to move, the grants they stop and start inheriting,
/// and the Views that use the folders involved. Remotes from several folders are reviewed per
/// folder. A move that changes inheritance, or whose inheritance is not known, needs to be
/// confirmed before saving.
#[function_component]
pub(super) fn MoveReview(props: &ReviewProps) -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    let acl = use_context::<AclContext>().expect("no ACL context");
    let form = use_context::<FormContext>();
    let audit = acl.check_privs(&["access", "acl"], PRIV_ACCESS_AUDIT);
    let all_views = acl.check_privs(&["view"], PRIV_RESOURCE_AUDIT);
    let active = props.active;
    // The whole list, as a missing `/folder` node has no revision. The server checks the move
    // against the revision of the entries shown.
    let grants = use_review_load((active, audit, props.reload), {
        let form = form.clone();
        move || {
            let form = form.clone();
            async move {
                let set_digest = |digest: Value| {
                    if let Some(form) = &form {
                        form.write().set_field_value(ACL_DIGEST, digest);
                    }
                };
                active.then_some(())?;
                set_digest("".into());
                audit.then_some(())?;
                let result = crate::pdm_client().read_acl(None, false).await;
                Some(
                    result
                        .map(|(entries, digest)| {
                            set_digest(digest.map(Value::from).unwrap_or_default());
                            entries
                        })
                        .map_err(|e| crate::error_text(&e)),
                )
            }
        }
    });
    let views = use_review_load(active, move || async move {
        active.then_some(())?;
        Some(
            crate::pdm_client()
                .list_views()
                .await
                .map_err(|e| crate::error_text(&e)),
        )
    });
    // a different move, or one reviewed again, needs its own confirmation
    let key = (
        active,
        props.sources.clone(),
        props.new.clone(),
        props.reload,
    );
    use_effect_with(key, move |(active, _, _, _)| {
        if *active {
            if let Some(form) = form {
                form.write().set_field_value(CONFIRM, false.into());
            }
        }
    });

    let new = inherited_from(&catalog, &props.new);
    // per source, the folders that its remotes leave and enter
    let differences: Vec<_> = props
        .sources
        .iter()
        .map(|source| {
            let old = inherited_from(&catalog, &source.folder);
            old.as_ref().zip(new.as_ref()).map(|(old, new)| {
                (
                    old.difference(new).copied().collect::<BTreeSet<_>>(),
                    new.difference(old).copied().collect::<BTreeSet<_>>(),
                )
            })
        })
        .collect();
    let changes: Vec<_> = differences
        .iter()
        .map(|difference| {
            let difference = difference.as_ref().map(|(left, entered)| (left, entered));
            inheritance(difference, audit, grants.as_ref())
        })
        .collect();
    let loading = changes.contains(&Inheritance::Loading);
    let needs_confirmation = active && changes.iter().any(Inheritance::needs_confirmation);

    // The field stays mounted while the dialog is open: the form does not recheck its validity
    // when a field goes away. A disabled field takes no part in validation.
    let confirm = Checkbox::new()
        .key(CONFIRM)
        .name(CONFIRM)
        .submit(false)
        .disabled(!needs_confirmation)
        .class((!needs_confirmation || loading).then_some(Display::None))
        .box_label(tr!("Confirm the permission changes"))
        .validate(|checked: &bool| {
            anyhow::ensure!(*checked, tr!("Confirm the permission changes"));
            Ok(())
        });
    if !active {
        return confirm.into();
    }

    let location = |path: &str| match path {
        "" => tr!("No folder"),
        path if catalog.openable(path) => path.to_owned(),
        _ => tr!("Not readable"),
    };
    let view_row = match views.as_ref() {
        None => Some(tr!("Loading...").into()),
        Some(Err(e)) => Some(tr!("Not available: {0}", e).into()),
        Some(Ok(_)) if differences.iter().any(Option::is_none) => Some(tr!("Not readable").into()),
        Some(Ok(views)) => {
            let involved = |path: &str| {
                differences
                    .iter()
                    .flatten()
                    .any(|(left, entered)| left.contains(path) || entered.contains(path))
            };
            let mut matched: Vec<_> = views
                .iter()
                .filter(|v| v.source_folder.as_deref().is_some_and(involved))
                .map(|v| v.id.clone())
                .collect();
            matched.sort();
            let list = matched.join(", ");
            match (matched.len(), all_views) {
                (0, _) => None,
                (n, true) => Some(list_line(tr!("{0}: {1}", n, list), list)),
                (_, false) => Some(list_line(tr!("Visible: {0}", list), list)),
            }
        }
    };
    let row = |class: Option<&'static str>, label: String, value: Html| {
        html! { <><dt {class}>{label}</dt><dd {class}>{value}</dd></> }
    };
    // Remotes from several folders share the target, which then comes first, and each folder
    // names its remotes in a section of its own.
    let several = props.sources.len() > 1;
    let section = several.then_some("pdm-review-section");
    let to = row(None, tr!("To"), location(&props.new).into());
    let mut rows = Vec::new();
    if several {
        rows.push(to.clone());
    }
    for (source, changes) in props.sources.iter().zip(&changes) {
        rows.push(row(section, tr!("From"), location(&source.folder).into()));
        if !several {
            rows.push(to.clone());
        }
        if several || props.show_remotes {
            let list = source.remotes.join(", ");
            let display = if source.remotes.len() > 1 {
                tr!("{0}: {1}", source.remotes.len(), list)
            } else {
                list.clone()
            };
            rows.push(row(None, tr!("Remotes"), list_line(display, list)));
        }
        rows.push(row(None, tr!("Folder Permissions"), changes.render()));
    }
    rows.extend(view_row.map(|views| row(section, tr!("Views"), views)));
    Container::new()
        .class("pdm-move-review")
        .with_child(html! { <dl class="pdm-placement-review">{for rows}</dl> })
        .with_child(confirm)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_known_empty_change_needs_no_acknowledgement() {
        let (paths, none) = (BTreeSet::from(["site"]), BTreeSet::new());
        let failed = Err("unavailable".into());
        assert_eq!(
            inheritance(Some((&paths, &none)), true, Some(&failed)),
            Inheritance::Unavailable("unavailable")
        );
        assert!(inheritance(Some((&none, &paths)), false, Some(&Ok(vec![]))).needs_confirmation());
        assert!(inheritance(None, true, Some(&Ok(vec![]))).needs_confirmation());
        assert!(inheritance(Some((&paths, &none)), true, None).needs_confirmation());
        assert!(!inheritance(Some((&paths, &paths)), true, Some(&Ok(vec![]))).needs_confirmation());
        assert!(!inheritance(Some((&none, &none)), false, None).needs_confirmation());
    }

    #[test]
    fn matching_grants_propagate_from_a_changed_ancestor() {
        let entries = serde_json::from_value::<Vec<AclListItem>>(serde_json::json!([
            {
                "path": "/folder/eu/at", "ugid": "alice@pam", "ugid_type": "user",
                "propagate": true, "roleid": "ResourceOperator",
            },
            {
                "path": "/folder/eu/at", "ugid": "bob@pam", "ugid_type": "user",
                "propagate": false, "roleid": "Auditor",
            },
            {
                "path": "/folder/eu/atlas", "ugid": "c@pam", "ugid_type": "user",
                "propagate": true, "roleid": "Auditor",
            },
            {
                "path": "/folder/eu", "ugid": "dave@pam", "ugid_type": "user",
                "propagate": true, "roleid": "NoAccess",
            },
        ]))
        .unwrap();
        assert_eq!(
            grants_on(&entries, &BTreeSet::from(["eu/at"])),
            ["alice@pam · ResourceOperator · /folder/eu/at"]
        );
        assert_eq!(
            grants_on(&entries, &BTreeSet::from(["eu"])),
            ["dave@pam · NoAccess · /folder/eu"]
        );
        assert_eq!(
            grants_on(&entries, &BTreeSet::from(["eu", "eu/at"])),
            [
                "dave@pam · NoAccess · /folder/eu",
                "alice@pam · ResourceOperator · /folder/eu/at"
            ]
        );
        assert!(grants_on(&entries, &BTreeSet::from(["at"])).is_empty());
    }

    #[test]
    fn inherited_folders_are_full_paths() {
        let catalog = crate::folders::test_catalog(serde_json::json!({
            "folders": [
                {"folder": "vienna", "ancestor-only": false},
                {"folder": "vienna/test", "ancestor-only": false},
                {"folder": "berlin", "ancestor-only": false},
                {"folder": "berlin/test", "ancestor-only": false},
            ],
            "remotes": [],
        }));
        let set =
            |path| inherited_from(&catalog, path).map(|set| set.into_iter().collect::<Vec<_>>());
        assert_eq!(set("vienna/test").unwrap(), ["vienna", "vienna/test"]);
        assert_eq!(set("berlin/test").unwrap(), ["berlin", "berlin/test"]);
        assert_eq!(set("").unwrap(), Vec::<&str>::new());
        assert_eq!(set("unknown"), None);
    }
}
