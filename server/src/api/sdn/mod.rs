use std::collections::HashSet;

use anyhow::Error;

use proxmox_access_control::CachedUserInfo;
use proxmox_router::{Router, RpcEnvironment, SubdirMap, http_bail, list_subdirs_api_method};
use proxmox_sortable_macro::sortable;

use crate::context::PdmApplication;
use pdm_api_types::remotes::{Remote, RemoteType};
use pdm_api_types::{Authid, PRIV_RESOURCE_MODIFY};

use crate::acl::Access;
use crate::api::remotes::RemoteIterator;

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

fn audited_pve_remotes(
    rpcenv: &dyn RpcEnvironment,
    app: &PdmApplication,
    names: Option<&HashSet<String>>,
) -> Result<impl Iterator<Item = Remote> + use<>, Error> {
    let access = Access::new(rpcenv, app)?;
    if !access.may_audit_below(&["resource"])? {
        http_bail!(FORBIDDEN, "user has no access to resources");
    }

    let mut iter =
        RemoteIterator::from_placement(access.placement()?)?.remote_type(RemoteType::Pve);
    if let Some(names) = names {
        iter = iter.name_filter(names);
    }
    Ok(iter
        .into_iter()
        .filter_map(move |(name, remote)| access.may_audit(&["resource", &name]).then_some(remote)))
}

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
