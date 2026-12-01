use std::collections::HashMap;

use anyhow::Error;
use proxmox_router::{Permission, Router, RpcEnvironment, http_bail};
use proxmox_schema::api;

use pdm_api_types::folders::{
    DeletableFolderProperty, FOLDER_PATH_SCHEMA, FOLDER_REMOTES_SCHEMA, Folder, FolderEntry,
    FolderListEntry, FolderUpdater, MAX_FOLDER_MOVE_REMOTES, folder_acl_path, folder_ancestry,
    folder_is_below, folder_order,
};
use pdm_api_types::{Authid, ConfigDigest, PRIV_ACCESS_MODIFY};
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
            remotes: {
                schema: FOLDER_REMOTES_SCHEMA,
                optional: true,
            },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
            "acl-digest": {
                type: ConfigDigest,
                optional: true,
            },
            "remotes-digest": {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    access: {
        permission: &ADMIN,
        description: "Moving a remote into the folder also requires Resource.Modify on the remote.",
    },
)]
/// Update the comment of a remote folder, or move remotes into it. Moving is refused if the access
/// control list changed since `acl-digest`, or if the remote placements changed since
/// `remotes-digest`, against which the caller reviewed the moves.
#[allow(clippy::too_many_arguments)]
pub async fn update_folder(
    #[state] app: PdmApplication,
    folder: String,
    updater: FolderUpdater,
    delete: Option<Vec<DeletableFolderProperty>>,
    remotes: Option<Vec<String>>,
    digest: Option<ConfigDigest>,
    acl_digest: Option<ConfigDigest>,
    remotes_digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let FolderUpdater { comment } = updater;
    let ids = remotes.unwrap_or_default();
    // Enforce here in addition to FOLDER_REMOTES_SCHEMA because form-encoded requests parsed via
    // proxmox-schema's parse_parameter_strings do not check array max_length.
    if ids.len() > MAX_FOLDER_MOVE_REMOTES {
        http_bail!(
            BAD_REQUEST,
            "cannot move more than {MAX_FOLDER_MOVE_REMOTES} remotes in one request"
        );
    }
    if !ids.is_empty()
        && (comment.is_some()
            || delete.as_ref().is_some_and(|props| !props.is_empty())
            || digest.is_some())
    {
        http_bail!(
            BAD_REQUEST,
            "cannot update folder properties and move remotes in the same request"
        );
    }
    let caller = auth_id(rpcenv)?;
    // Another mutation can hold the lock of a remote while it waits for the remote, and waiting for
    // the locks must not stall a thread of the async runtime.
    tokio::task::spawn_blocking(move || {
        if ids.is_empty() {
            update_properties(&app, caller, &folder, comment, delete, digest)
        } else {
            file_remotes(&app, caller, &folder, &ids, acl_digest, remotes_digest)
        }
    })
    .await?
}

fn update_properties(
    app: &PdmApplication,
    caller: Authid,
    folder: &str,
    comment: Option<String>,
    delete: Option<Vec<DeletableFolderProperty>>,
    digest: Option<ConfigDigest>,
) -> Result<(), Error> {
    // a change of the comment alone does not depend on the remotes, so it does not lock them
    let locked = LockedPlacement::new(app, caller)?;
    let mut config = editable(&locked, digest.as_ref())?;
    let Some(FolderEntry::Folder(entry)) = config.get_mut(folder) else {
        http_bail!(NOT_FOUND, "no such folder '{folder}'");
    };
    let previous = entry.clone();
    for prop in delete.into_iter().flatten() {
        match prop {
            DeletableFolderProperty::Comment => entry.comment = None,
        }
    }
    if comment.is_some() {
        entry.comment = comment;
    }
    if *entry != previous {
        let tree = FolderTree::try_from(config)?;
        folders::save_config(app.product_config(), &tree)?;
    }
    Ok(())
}

fn file_remotes(
    app: &PdmApplication,
    caller: Authid,
    folder: &str,
    ids: &[String],
    acl_digest: Option<ConfigDigest>,
    remotes_digest: Option<ConfigDigest>,
) -> Result<(), Error> {
    let locked = LockedPlacement::changing_remotes(app, caller, ids.iter().map(String::as_str))?;
    let (current_remotes, current_remotes_digest) = locked.remote_config()?;
    let mut remotes = current_remotes.clone();
    let moves = locked.move_remotes(&mut remotes, Some(folder), acl_digest.as_ref())?;
    if !moves.is_empty() {
        LockedPlacement::check_reviewed(
            current_remotes_digest,
            remotes_digest.as_ref(),
            "remotes",
        )?;
        pdm_config::remotes::save_config(remotes)?;
        moves.log();
    }
    Ok(())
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
