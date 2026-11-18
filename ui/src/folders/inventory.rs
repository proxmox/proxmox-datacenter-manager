use pdm_api_types::folders::folder_ancestry;
use proxmox_yew_comp::utils::set_location_href;
use pwt::css::{AlignItems, FlexFit, JustifyContent};
use pwt::prelude::*;
use pwt::widget::{Button, Column, Container};

use super::{FolderCatalog, FolderScope};
use crate::remotes::RemoteConfigPanel;
use crate::renderer::empty_state;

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

/// The page of a folder: the remotes of its subtree.
#[function_component]
pub(crate) fn FolderInventory(props: &FolderProps) -> Html {
    let catalog = use_context::<FolderCatalog>().unwrap_or_default();
    // the menu shows this page only for a folder the caller may read, but the catalog can
    // change before the menu does
    if !catalog.openable(&props.path) {
        return html! { <FolderUnavailable path={props.path.clone()} /> };
    }
    let remotes: Html = RemoteConfigPanel::new().into();
    html! {
        <ContextProvider<FolderScope> context={FolderScope(props.path.clone())}>
            {remotes}
        </ContextProvider<FolderScope>>
    }
}
