use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Error};
use pdm_api_types::folders::Folder;
use pdm_api_types::remotes::Remote;
use pdm_api_types::resource::{AsResourceView, ResourceView};
use pdm_api_types::{
    AccessControlConfig, Authid, ConfigDigest, PRIV_ACCESS_MODIFY, PRIV_RESOURCE_AUDIT,
};
use pdm_config::folders::FolderTree;
use proxmox_access_control::init::AccessControlConfig as _;
use proxmox_router::{RpcEnvironment, http_bail};
use proxmox_section_config::typed::SectionConfigData;

use crate::context::{PdmApplication, PlacementError, PlacementIndex};

mod permissions;
mod scope;
pub(crate) use permissions::LockedPlacement;
pub use permissions::PlacementPermissions;
pub(crate) use scope::ReadScope;

pub(crate) fn auth_id(rpcenv: &dyn RpcEnvironment) -> Result<Authid, Error> {
    rpcenv.get_auth_id().context("no authid available")?.parse()
}

/// The privileges of one caller, evaluated against one ACL and placement snapshot.
#[derive(Clone)]
pub struct Access {
    permissions: Arc<PlacementPermissions>,
    auth_id: Authid,
}

impl Access {
    pub fn new(rpcenv: &dyn RpcEnvironment, app: &PdmApplication) -> Result<Self, Error> {
        Self::for_caller(auth_id(rpcenv)?, app)
    }

    /// For checks outside of the request, like those of a worker the caller started.
    pub fn for_caller(auth_id: Authid, app: &PdmApplication) -> Result<Self, Error> {
        Ok(Self {
            permissions: PlacementPermissions::new(app)?,
            auth_id,
        })
    }

    /// Read the placement from the files instead of the shared cache, which can lag behind them,
    /// for a caller that pairs the result with what it reads under a configuration lock.
    pub(crate) fn loaded(auth_id: Authid, app: &PdmApplication) -> Result<Self, Error> {
        Ok(Self {
            permissions: PlacementPermissions::loaded(app)?,
            auth_id,
        })
    }

    pub fn auth_id(&self) -> &Authid {
        &self.auth_id
    }

    /// The snapshot, to evaluate the privileges of another user.
    pub fn permissions(&self) -> &PlacementPermissions {
        &self.permissions
    }

    pub fn privs(&self, path: &[&str]) -> u64 {
        self.permissions.lookup_privs(&self.auth_id, path)
    }

    pub fn check(&self, path: &[&str], privs: u64) -> Result<(), Error> {
        self.permissions
            .check_privs(&self.auth_id, path, privs, false)
    }

    pub fn any_below(&self, path: &[&str], privs: u64) -> Result<bool, Error> {
        self.permissions.any_privs_below(&self.auth_id, path, privs)
    }

    pub fn may_audit(&self, path: &[&str]) -> bool {
        self.privs(path) & PRIV_RESOURCE_AUDIT != 0
    }

    pub fn check_audit(&self, path: &[&str]) -> Result<(), Error> {
        self.check(path, PRIV_RESOURCE_AUDIT)
    }

    pub fn may_audit_below(&self, path: &[&str]) -> Result<bool, Error> {
        self.any_below(path, PRIV_RESOURCE_AUDIT)
    }

    pub fn may_audit_resource(&self, remote: &str, resource: &impl AsResourceView) -> bool {
        let object = |kind, id: &str| self.may_audit(&["resource", remote, kind, id]);
        match resource.as_resource_view() {
            ResourceView::PveQemu(r) => object("guest", &r.vmid.to_string()),
            ResourceView::PveLxc(r) => object("guest", &r.vmid.to_string()),
            ResourceView::PveNode(r) => object("node", &r.node),
            ResourceView::PbsNode(r) => object("node", &r.name),
            ResourceView::PveStorage(r) => object("storage", &r.storage),
            ResourceView::PbsDatastore(r) => object("datastore", &r.name),
            ResourceView::PveNetwork(_) => self.may_audit(&["resource", remote]),
        }
    }

    pub fn is_superuser(&self) -> bool {
        AccessControlConfig.is_superuser(&self.auth_id)
    }

    pub fn is_access_admin(&self) -> bool {
        self.privs(&["access", "acl"]) & PRIV_ACCESS_MODIFY != 0
    }

    pub fn require_access_admin(&self) -> Result<(), Error> {
        self.check(&["access", "acl"], PRIV_ACCESS_MODIFY)
    }

    /// Access administrators read every folder.
    pub fn can_read_folder(&self, path: &str) -> bool {
        self.is_access_admin() || self.may_audit(&["folder", path])
    }

    /// The folder reference, unless the caller may not read that folder.
    pub fn visible_folder(&self, folder: Option<String>) -> Option<String> {
        folder.filter(|path| self.can_read_folder(path))
    }

    /// The folder, if the caller may read it. Refuses before revealing whether it exists.
    pub fn require_folder(&self, path: &str) -> Result<&Folder, Error> {
        if !self.can_read_folder(path) {
            http_bail!(FORBIDDEN, "permission check failed");
        }
        let Some(folder) = self.folders()?.0.get(path) else {
            http_bail!(NOT_FOUND, "no such folder '{path}'");
        };
        Ok(folder)
    }

    pub fn placement(&self) -> Result<&PlacementIndex, PlacementError> {
        self.permissions.placement()
    }

    pub fn remote_config(
        &self,
    ) -> Result<&(SectionConfigData<Remote>, ConfigDigest), PlacementError> {
        self.placement()?.remotes()
    }

    pub fn remotes(&self) -> Result<&SectionConfigData<Remote>, PlacementError> {
        Ok(&self.remote_config()?.0)
    }

    pub fn folders(&self) -> Result<&(FolderTree, ConfigDigest), PlacementError> {
        self.placement()?.folders()
    }
}

/// The ACL file, whose revision tells whether a placement read belongs to a loaded ACL.
static ACL_FILE: OnceLock<PathBuf> = OnceLock::new();

pub fn init(path: impl AsRef<Path>) -> Result<(), Error> {
    let _ = ACL_FILE.set(path.as_ref().join("acl.cfg"));
    proxmox_access_control::init::init_with_acl_write_guard(
        &pdm_api_types::AccessControlConfig,
        path,
        guard_folder_acl,
    )
}

fn guard_folder_acl(
    update: &proxmox_access_control::init::AclUpdate<'_>,
) -> Result<Option<Box<dyn std::any::Any + Send>>, Error> {
    let parts = proxmox_access_control::acl::split_acl_path(update.path);
    if parts.first() != Some(&"folder") {
        return Ok(None);
    }
    let app = crate::context::pdm_application();
    let guard = if update.delete {
        // Historical paths need not name a current folder, or even be valid for a new grant.
        pdm_config::folders::lock_config(app.product_config())?
    } else {
        pdm_api_types::AccessControlConfig.check_acl_path(update.path)?;
        let locked = LockedPlacement::new(&app, update.caller.clone())?;
        locked.require_folder(&parts[1..].join("/"))?;
        locked.into_guard()
    };
    Ok(Some(Box::new(guard)))
}

/// Remove all ACL entries on `path` and on the paths below it.
///
/// Used when removing the object the path refers to, so that a new object with the same ID does
/// not inherit its permissions. Must run in the privileged API daemon.
pub(crate) fn remove_acl_subtree(path: &str) -> Result<(), Error> {
    let _lock = proxmox_access_control::acl::lock_config()?;
    let (mut tree, _digest) = proxmox_access_control::acl::config()?;

    if tree.find_node(path).is_some() {
        tree.delete_node(path);
        proxmox_access_control::acl::save_config(&tree)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use proxmox_access_control::init::AccessControlConfig as _;
    use proxmox_router::{Permission, Router, SubRoute};

    fn collect_privilege_paths(permission: &Permission, paths: &mut Vec<String>) {
        match permission {
            Permission::Privilege(components, _, _) => {
                let components: Vec<&str> = components
                    .iter()
                    .map(|c| if c.starts_with('{') { "id" } else { *c })
                    .collect();
                paths.push(format!("/{}", components.join("/")));
            }
            Permission::WithParam(_, permission) => collect_privilege_paths(permission, paths),
            Permission::And(permissions) | Permission::Or(permissions) => {
                for permission in permissions.iter() {
                    collect_privilege_paths(permission, paths);
                }
            }
            _ => {}
        }
    }

    fn collect_router_paths(router: &Router, paths: &mut Vec<String>) {
        for method in [router.get, router.put, router.post, router.delete]
            .into_iter()
            .flatten()
        {
            collect_privilege_paths(method.access.permission, paths);
        }
        match router.subroute {
            Some(SubRoute::Map(subdirs)) => {
                for (_, router) in subdirs {
                    collect_router_paths(router, paths);
                }
            }
            Some(SubRoute::MatchAll { router, .. }) => collect_router_paths(router, paths),
            None => {}
        }
    }

    /// Privileges on a path that cannot be added to the ACL could only be granted through a
    /// propagating ACL on a parent path.
    #[test]
    fn checked_privilege_paths_are_valid_acl_paths() {
        let mut paths = Vec::new();
        collect_router_paths(&crate::api::ROUTER, &mut paths);
        assert!(!paths.is_empty());

        for path in paths {
            assert!(
                pdm_api_types::AccessControlConfig
                    .check_acl_path(&path)
                    .is_ok(),
                "endpoints check privileges on '{path}', which is not a valid ACL path"
            );
        }
    }
}
