use std::collections::{BTreeSet, HashMap};

use anyhow::Error;
use proxmox_access_control::acl::split_acl_path;

use pdm_api_types::PRIVILEGES;
use pdm_api_types::folders::{folder_acl_path, folder_parent};
use pdm_api_types::permission_projection::{
    PathMasks, PermissionProjection, PlacementSource, PrivilegeMask,
};

use crate::acl::Access;

impl Access {
    pub(crate) fn projection(&self) -> Result<PermissionProjection, Error> {
        let (permissions, caller) = (&self.permissions, &self.auth_id);
        let named = PRIVILEGES.iter().fold(0, |mask, (_, bit)| mask | bit);
        let mut paths = BTreeSet::from([String::from("/"), "/resource".into(), "/folder".into()]);
        // Only the caller's own ACL change points witness an object path, not another user's
        // entries on a remote that the caller happens to know.
        for path in permissions.change_points(caller, &[])? {
            let components = split_acl_path(&path);
            if components.first() == Some(&"folder") {
                continue;
            }
            let mut prefix = String::new();
            for component in components {
                prefix.push('/');
                prefix.push_str(component);
                paths.insert(prefix.clone());
            }
        }
        // A source that cannot be read leaves out only the paths that depend on it.
        let mut unavailable = Vec::new();
        let index = self.placement()?;
        match index.remotes() {
            Ok((remotes, _)) => paths.extend(
                remotes
                    .keys()
                    .filter(|id| self.may_audit(&["resource", id]))
                    .map(|id| format!("/resource/{id}")),
            ),
            Err(_) => unavailable.push(PlacementSource::Remotes),
        }
        // The privileges below each folder, from one evaluation per folder added to the folders
        // above it and to `/folder`, instead of a search of the tree per listed folder.
        let mut folders_below = HashMap::new();
        match index.folders() {
            Ok((tree, _)) => {
                for path in tree.paths() {
                    let privs = self.privs(&["folder", path]);
                    let mut parent = folder_parent(path);
                    while let Some(folder) = parent {
                        *folders_below.entry(folder_acl_path(folder)).or_default() |= privs;
                        parent = folder_parent(folder);
                    }
                    *folders_below.entry("/folder".into()).or_default() |= privs;
                    if self.can_read_folder(path) {
                        paths.insert(folder_acl_path(path));
                    }
                }
            }
            Err(_) => unavailable.push(PlacementSource::Folders),
        }
        let paths = paths
            .into_iter()
            .map(|path| {
                let parts = split_acl_path(&path);
                let below = match parts.first() {
                    Some(&"folder") => folders_below.get(&path).copied().unwrap_or(0),
                    _ => permissions.below_mask(caller, &parts, named)?.0,
                };
                let masks = PathMasks {
                    effective: PrivilegeMask(self.privs(&parts) & named),
                    descendants: PrivilegeMask(permissions.child_privs(caller, &parts) & named),
                    any_below: PrivilegeMask(below & named),
                };
                Ok((path, masks))
            })
            .collect::<Result<_, Error>>()?;
        Ok(PermissionProjection { paths, unavailable })
    }
}
