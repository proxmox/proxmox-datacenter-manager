use anyhow::Error;

pub(crate) fn init() {
    static ACCESS_CONTROL_CONFIG: pdm_api_types::AccessControlConfig =
        pdm_api_types::AccessControlConfig;

    proxmox_access_control::init::init(&ACCESS_CONTROL_CONFIG, pdm_buildcfg::configdir!("/access"))
        .expect("failed to setup access control config");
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
