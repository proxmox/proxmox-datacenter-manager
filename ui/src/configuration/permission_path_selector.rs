use pdm_api_types::folders::folder_order;
use proxmox_yew_comp::{AclPathCandidate, AclPathSelector};
use pwt::prelude::*;
use pwt::widget::{Column, error_message};
use pwt_macros::{builder, widget};

use crate::ViewListContext;
use crate::folders::{CatalogStatus, FolderCatalog};

static PREDEFINED_PATHS: &[&str] = &[
    "/",
    "/access",
    "/access/acl",
    "/access/domains",
    "/access/users",
    "/resource",
    "/system",
    "/system/auto-installation",
    "/system/certificates",
    "/system/log",
    "/system/network",
    "/system/network/dns",
    "/system/network/interfaces",
    "/system/notes",
    "/system/status",
    "/system/tasks",
    "/system/time",
    "/view",
];

#[widget(comp=PdmPermissionPathSelector, @input, @element)]
#[derive(Clone, PartialEq, Properties)]
#[builder]
pub struct PermissionPathSelector {}

impl PermissionPathSelector {
    pub(super) fn new() -> Self {
        yew::props!(Self {})
    }
}

/// A path that the picker shows as it is.
pub(crate) fn path_candidate(path: impl Into<AttrValue>) -> AclPathCandidate {
    let path = path.into();
    AclPathCandidate {
        label: path.clone(),
        path,
    }
}

fn candidates(catalog: &FolderCatalog, views: &[String]) -> Vec<AclPathCandidate> {
    let mut list: Vec<_> = PREDEFINED_PATHS
        .iter()
        .map(|&p| path_candidate(p))
        .chain(
            catalog
                .remotes()
                .iter()
                .map(|r| path_candidate(format!("/resource/{}", r.id))),
        )
        .chain(views.iter().map(|id| path_candidate(format!("/view/{id}"))))
        .chain(
            catalog
                .folders()
                .filter(|f| f.openable())
                .map(|f| path_candidate(f.acl_path())),
        )
        .collect();
    // by component, which lists a folder before its subfolders
    list.sort_unstable_by(|a, b| folder_order(&a.path, &b.path));
    list.dedup_by(|a, b| a.path == b.path);
    list
}

#[function_component(PdmPermissionPathSelector)]
fn pdm_permission_path_selector(props: &PermissionPathSelector) -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    let views = use_context::<ViewListContext>().expect("no View list");
    let list = use_memo((catalog.clone(), views.ids()), |(catalog, views)| {
        candidates(catalog, views)
    });
    let selector = AclPathSelector::new()
        .with_std_props(&props.std_props)
        .with_input_props(&props.input_props)
        .class("pdm-acl-path")
        .candidates(list);
    let mut column = Column::new().with_child(selector);
    if let CatalogStatus::Failed { folders, remotes } = catalog.status() {
        if let Some(e) = folders {
            column.add_child(error_message(&tr!("Folder list not updated: {0}", e)));
        }
        if let Some(e) = remotes {
            column.add_child(error_message(&tr!("Remote list not updated: {0}", e)));
        }
    }
    if let Some(e) = views.error() {
        column.add_child(error_message(&tr!("View list not updated: {0}", e)));
    }
    column.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::test_catalog;
    use serde_json::json;

    #[test]
    fn catalog_and_view_choices_arrive_independently() {
        let catalog = test_catalog(json!({
            "folders": [
                {"folder": "austria", "ancestor-only": false},
                {"folder": "austria-west", "ancestor-only": false},
                {"folder": "austria/vienna", "ancestor-only": false},
                {"folder": "london", "ancestor-only": true},
            ],
            "remotes": [{"id": "node", "ty": "pve", "disabled": true}],
        }));
        let views = ["status".to_owned(), "status".to_owned()];
        assert!(
            candidates(&FolderCatalog::default(), &views)
                .iter()
                .any(|c| c.path == "/view/status")
        );
        let catalog_only = candidates(&catalog, &[]);
        assert!(catalog_only.iter().any(|c| c.path == "/resource/node"));
        let all = candidates(&catalog, &views);
        assert_eq!(all.len(), catalog_only.len() + 1);
        assert!(
            all.windows(2)
                .all(|p| folder_order(&p[0].path, &p[1].path).is_lt())
        );
        let folders: Vec<_> = all
            .iter()
            .filter(|c| c.path.starts_with("/folder"))
            .collect();
        let paths: Vec<_> = folders.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/folder/austria",
                "/folder/austria/vienna",
                "/folder/austria-west"
            ]
        );
        assert!(folders.iter().all(|c| c.label == c.path));
    }
}
