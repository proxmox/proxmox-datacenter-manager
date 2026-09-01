use anyhow::Error;

use proxmox_access_control::CachedUserInfo;
use proxmox_router::{Router, SubdirMap, list_subdirs_api_method};
use proxmox_sortable_macro::sortable;

use pdm_api_types::{Authid, PRIV_RESOURCE_MODIFY};

pub mod controllers;
pub mod vnets;
pub mod zones;

#[sortable]
pub const SUBDIRS: SubdirMap = &sorted!([
    ("controllers", &controllers::ROUTER),
    ("vnets", &vnets::ROUTER),
    ("zones", &zones::ROUTER),
]);

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

/// Check that the user may modify each remote an SDN object is to be created on.
fn check_remotes_modify<'a>(
    auth_id: &Authid,
    remotes: impl IntoIterator<Item = &'a str>,
) -> Result<(), Error> {
    let user_info = CachedUserInfo::new()?;
    for remote in remotes {
        user_info.check_privs(auth_id, &["resource", remote], PRIV_RESOURCE_MODIFY, false)?;
    }
    Ok(())
}
