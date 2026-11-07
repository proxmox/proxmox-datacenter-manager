use std::io::ErrorKind;
use std::path::PathBuf;

use anyhow::Error;
use proxmox_router::{Permission, Router, RpcEnvironment};
use proxmox_schema::api;

use pdm_api_types::ConfigDigest;
use pdm_api_types::folders::FOLDER_PATH_SCHEMA;

use super::ADMIN;
use crate::acl::{Access, LockedPlacement, auth_id};
use crate::api::config::notes::read_notes;
use crate::context::{PdmApplication, PlacementError};

pub(super) const ROUTER: Router = Router::new()
    .get(&API_METHOD_GET_NOTES)
    .put(&API_METHOD_UPDATE_NOTES);

/// Folder names cannot contain `+`, so the file name identifies one folder path.
fn path(app: &PdmApplication, folder: &str) -> Result<PathBuf, Error> {
    FOLDER_PATH_SCHEMA.parse_simple_value(folder)?;
    let name = format!("folder-{}.md", folder.replace('/', "+"));
    Ok(app.product_config().config_dir().join(name))
}

pub(super) fn clear(app: &PdmApplication, folder: &str) -> Result<(), Error> {
    match std::fs::remove_file(path(app, folder)?) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[api(
    input: {
        properties: {
            folder: {
                schema: FOLDER_PATH_SCHEMA,
            },
        },
    },
    access: {
        // The path is a parameter, not a URI component, so the handler checks the folder.
        permission: &Permission::Anybody,
        description: "Requires Resource.Audit on the folder or Access.Modify on '/access/acl'.",
    },
    returns: {
        description: "Folder notes in Markdown format.",
        type: String,
    },
)]
/// Read folder notes.
pub fn get_notes(
    #[state] app: PdmApplication,
    folder: String,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<String, Error> {
    let path = path(&app, &folder)?;
    let revision = |access: Access| -> Result<ConfigDigest, Error> {
        access.require_folder(&folder)?;
        Ok(access.folders()?.1.clone())
    };
    // A folder removed and created again with other readers between the check and the read has
    // other notes, so the check must still hold for the same folder configuration afterwards.
    for _ in 0..2 {
        let before = revision(Access::new(rpcenv, &app)?)?;
        let (notes, digest) = read_notes(&path)?;
        if revision(Access::new(rpcenv, &app)?)? == before {
            rpcenv["digest"] = digest.to_hex().into();
            return Ok(notes);
        }
    }
    Err(PlacementError::Changing.into())
}

#[api(
    input: {
        properties: {
            folder: {
                schema: FOLDER_PATH_SCHEMA,
            },
            notes: {
                description: "New folder notes in Markdown format.",
                type: String,
            },
            digest: {
                type: ConfigDigest,
            },
        },
    },
    access: {
        permission: &ADMIN,
    },
)]
/// Replace the folder notes if they have not changed since they were read.
pub fn update_notes(
    #[state] app: PdmApplication,
    folder: String,
    notes: String,
    digest: ConfigDigest,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let locked = LockedPlacement::new(&app, auth_id(rpcenv)?)?;
    locked.require_access_admin()?;
    locked.require_folder(&folder)?;
    let path = path(&app, &folder)?;
    read_notes(&path)?.1.detect_modification(Some(&digest))?;
    proxmox_sys::fs::replace_file(
        path,
        notes.as_bytes(),
        app.product_config().default_file_create_options(),
        true,
    )
}
