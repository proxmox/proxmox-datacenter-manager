use std::collections::HashMap;

use anyhow::Error;
use proxmox_router::{Permission, Router, RpcEnvironment, http_bail};
use proxmox_schema::api;

use pdm_api_types::folders::{
    DeletableFolderProperty, FOLDER_PATH_SCHEMA, Folder, FolderEntry, FolderListEntry,
    FolderUpdater, folder_acl_path, folder_ancestry, folder_is_below, folder_order,
};
use pdm_api_types::{ConfigDigest, PRIV_ACCESS_MODIFY};
use pdm_config::folders::{self, FolderConfig, FolderTree};

use crate::acl::{Access, LockedPlacement, auth_id, remove_acl_subtree};
use crate::context::PdmApplication;

pub mod notes;

const ADMIN: Permission = Permission::Privilege(&["access", "acl"], PRIV_ACCESS_MODIFY, false);
pub const ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_FOLDERS)
    .post(&API_METHOD_ADD_FOLDER)
    .put(&API_METHOD_UPDATE_FOLDER)
    .delete(&API_METHOD_REMOVE_FOLDER)
    .subdirs(&[("notes", &notes::ROUTER)]);

#[api(
    input: {
        properties: {
            folder: {
                schema: FOLDER_PATH_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        // The path is a parameter, not a URI component, so the handler checks the folder.
        permission: &Permission::Anybody,
        description: "Lists the folders the user can read and their parents. Reading one folder \
            requires Resource.Audit on it or Access.Modify on '/access/acl'. Only the latter get \
            the digest of the configuration.",
    },
    returns: {
        description: "Readable folders and the parents that lead to them, or the requested one.",
        type: Array,
        items: {
            type: FolderListEntry,
        },
    },
)]
/// List remote folders, or read one.
pub fn list_folders(
    #[state] app: PdmApplication,
    folder: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<FolderListEntry>, Error> {
    let access = Access::new(rpcenv, &app)?;
    let (tree, digest) = access.folders()?;
    let entries = match folder {
        Some(path) => vec![FolderListEntry {
            folder: access.require_folder(&path)?.clone(),
            ancestor_only: false,
        }],
        None => {
            let mut visible = HashMap::new();
            for path in tree.paths() {
                if access.can_read_folder(path) {
                    for ancestor in folder_ancestry(path) {
                        visible.entry(ancestor).or_insert(true);
                    }
                    visible.insert(path, false);
                }
            }
            let mut entries: Vec<_> = visible
                .into_iter()
                .filter_map(|(path, ancestor_only)| {
                    let mut folder = tree.get(path)?.clone();
                    if ancestor_only {
                        folder.comment = None;
                    }
                    Some(FolderListEntry {
                        folder,
                        ancestor_only,
                    })
                })
                .collect();
            entries.sort_by(|a, b| folder_order(&a.folder.path, &b.folder.path));
            entries
        }
    };
    // The digest covers folders the caller may not see, and only writers need it.
    if access.is_access_admin() {
        rpcenv["digest"] = digest.to_hex().into();
    }
    Ok(entries)
}

fn editable(
    locked: &LockedPlacement,
    digest: Option<&ConfigDigest>,
) -> Result<FolderConfig, Error> {
    locked.require_access_admin()?;
    let (tree, current) = locked.folders()?;
    current.detect_modification(digest)?;
    Ok(tree.entries().clone())
}

#[api(
    protected: true,
    input: {
        properties: {
            folder: {
                flatten: true,
                type: Folder,
            },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &ADMIN,
    },
)]
/// Create a remote folder, at the top level or in an existing folder.
pub fn add_folder(
    #[state] app: PdmApplication,
    folder: Folder,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let locked = LockedPlacement::new(&app, auth_id(rpcenv)?)?;
    let mut config = editable(&locked, digest.as_ref())?;
    let path = folder.path.clone();
    if config
        .insert(path.clone(), FolderEntry::Folder(folder))
        .is_some()
    {
        http_bail!(CONFLICT, "folder '{path}' already exists");
    }
    let tree = FolderTree::try_from(config)?;
    remove_acl_subtree(&folder_acl_path(&path))?;
    notes::clear(&app, &path)?;
    folders::save_config(app.product_config(), &tree)
}

#[api(
    input: {
        properties: {
            folder: {
                schema: FOLDER_PATH_SCHEMA,
            },
            updater: {
                flatten: true,
                type: FolderUpdater,
            },
            delete: {
                description: "Properties to clear.",
                type: Array,
                optional: true,
                items: {
                    type: DeletableFolderProperty,
                },
            },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &ADMIN,
    },
)]
/// Update the comment of a remote folder.
pub fn update_folder(
    #[state] app: PdmApplication,
    folder: String,
    updater: FolderUpdater,
    delete: Option<Vec<DeletableFolderProperty>>,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let FolderUpdater { comment } = updater;
    let locked = LockedPlacement::new(&app, auth_id(rpcenv)?)?;
    let mut config = editable(&locked, digest.as_ref())?;
    let Some(FolderEntry::Folder(entry)) = config.get_mut(&folder) else {
        http_bail!(NOT_FOUND, "no such folder '{folder}'");
    };
    for prop in delete.into_iter().flatten() {
        match prop {
            DeletableFolderProperty::Comment => entry.comment = None,
        }
    }
    if comment.is_some() {
        entry.comment = comment;
    }
    folders::save_config(app.product_config(), &FolderTree::try_from(config)?)
}

#[api(
    protected: true,
    input: {
        properties: {
            folder: {
                schema: FOLDER_PATH_SCHEMA,
            },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &ADMIN,
    },
)]
/// Remove an empty remote folder, its permission entries, and its notes.
pub fn remove_folder(
    #[state] app: PdmApplication,
    folder: String,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let locked = LockedPlacement::with_remotes(&app, auth_id(rpcenv)?)?;
    let mut config = editable(&locked, digest.as_ref())?;
    if config.remove(&folder).is_none() {
        http_bail!(NOT_FOUND, "no such folder '{folder}'");
    }
    if config.keys().any(|path| folder_is_below(&folder, path)) {
        http_bail!(CONFLICT, "remove the subfolders before deleting '{folder}'");
    }
    if locked
        .placement()?
        .members(&folder)?
        .is_some_and(|members| !members.is_empty())
    {
        http_bail!(CONFLICT, "move the remotes before deleting '{folder}'");
    }
    let (views, _) = pdm_config::views::config(app.product_config())?;
    if views
        .values()
        .any(|pdm_api_types::views::ViewConfigEntry::View(view)| {
            view.source_folder.as_ref() == Some(&folder)
        })
    {
        http_bail!(
            CONFLICT,
            "change the view sources before deleting '{folder}'"
        );
    }
    // Remove the section first: while the folder exists, a removed NoAccess entry would lift its
    // denial. Without the section the entries grant nothing, as placement walks only existing
    // folders, and a new folder at the same path removes what a failed cleanup leaves.
    folders::save_config(app.product_config(), &FolderTree::try_from(config)?)?;
    remove_acl_subtree(&folder_acl_path(&folder))?;
    notes::clear(&app, &folder)
}
