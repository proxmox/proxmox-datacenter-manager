//! Common `/api2/*/access/ticket` router.

use std::collections::{HashMap, HashSet};

use anyhow::{Error, bail};

use crate::acl::{Access, auth_id};
use crate::context::PdmApplication;
use proxmox_access_control::acl::AclTreeNode;
use proxmox_access_control::types::User;
use proxmox_router::{Permission, RpcEnvironment, http_bail, http_err};
use proxmox_router::{Router, SubdirMap, list_subdirs_api_method};
use proxmox_schema::api;
use proxmox_sortable_macro::sortable;

use pdm_api_types::{
    ACL_PATH_SCHEMA, Authid, PASSWORD_FORMAT, PDM_PASSWORD_SCHEMA, PRIV_ACCESS_AUDIT,
    PRIV_ACCESS_MODIFY, PRIVILEGES, Userid,
};

mod domains;
mod openid;
mod tfa;
mod users;

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    ("acl", &proxmox_access_control::api::ACL_ROUTER),
    ("domains", &domains::ROUTER),
    ("password", &Router::new().put(&API_METHOD_CHANGE_PASSWORD)),
    (
        "permission-projection",
        &Router::new().get(&API_METHOD_PERMISSION_PROJECTION)
    ),
    (
        "permissions",
        &Router::new().get(&API_METHOD_LIST_PERMISSIONS)
    ),
    ("roles", &proxmox_access_control::api::ROLE_ROUTER),
    ("tfa", &tfa::ROUTER),
    (
        "ticket",
        &Router::new()
            .post(&proxmox_auth_api::api::API_METHOD_CREATE_TICKET_HTTP_ONLY)
            .delete(&proxmox_auth_api::api::API_METHOD_LOGOUT),
    ),
    ("openid", &openid::ROUTER),
    ("users", &users::ROUTER),
]);

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

/// Perform first-factor (password) authentication only. Ignore password for root@pam itself, but
/// not for its API tokens. Otherwise check the current user's password.
///
/// This means that user admins need to type in their own password while editing a user, and
/// regular users, which can only change their own settings (checked at the API level), can change
/// their own settings using their own password.
async fn user_update_auth(
    rpcenv: &mut dyn RpcEnvironment,
    userid: &Userid,
    password: Option<String>,
    must_exist: bool,
) -> Result<(), Error> {
    let authid = auth_id(rpcenv)?;

    if &authid != Authid::root_auth_id() {
        let client_ip = rpcenv.get_client_ip().map(|sa| sa.ip());
        let password = password.ok_or_else(|| http_err!(UNAUTHORIZED, "missing password"))?;
        #[allow(clippy::let_unit_value)]
        {
            let _: () =
                crate::auth::authenticate_user(authid.user(), &password, client_ip.as_ref())
                    .await
                    .map_err(|err| http_err!(UNAUTHORIZED, "{}", err))?;
        }
    }

    // After authentication, verify that the to-be-modified user actually exists:
    if must_exist && authid.user() != userid {
        let (config, _digest) = proxmox_access_control::user::config()?;

        if config.lookup::<User>("user", userid.as_str()).is_err() {
            http_bail!(UNAUTHORIZED, "user '{}' does not exists.", userid);
        }
    }

    Ok(())
}

#[api(
    protected: true,
    input: {
        properties: {
            userid: {
                type: Userid,
            },
            password: {
                schema: PDM_PASSWORD_SCHEMA,
            },
            "confirmation-password": {
                type: String,
                description: "Current password of the calling user, required unless that is \
                    root@pam.",
                min_length: 1,
                max_length: 1024,
                format: &PASSWORD_FORMAT,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Everybody can change their own password. Changing the password of other \
            users requires Access.Modify on '/access/users', and only the superuser can change \
            it for users of the 'pam' realm.",
    },
)]
/// Change the password of a user.
pub async fn change_password(
    userid: Userid,
    password: String,
    confirmation_password: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<(), Error> {
    // Check the privileges first, so callers learn nothing about users they may not change.
    check_password_change(&Access::new(rpcenv, &app)?, &userid)?;

    user_update_auth(rpcenv, &userid, confirmation_password, false).await?;

    // Keep the user from being deleted until its password is stored.
    let _lock = proxmox_access_control::user::lock_config()?;
    let (config, _digest) = proxmox_access_control::user::config()?;
    config.lookup::<User>("user", userid.as_str())?;

    let authenticator = crate::auth::lookup_authenticator(userid.realm())?;
    let client_ip = rpcenv.get_client_ip().map(|sa| sa.ip());
    authenticator.store_password(userid.name(), &password, client_ip.as_ref())
}

/// Check if `auth_id` may set the password of `userid`.
///
/// Users may set their own, user administrators those of other users, except for the 'pam' realm,
/// where only the superuser may. API tokens may not set passwords at all.
fn check_password_change(access: &Access, userid: &Userid) -> Result<(), Error> {
    let auth_id = access.auth_id();
    if auth_id.is_token() {
        bail!("API tokens cannot change passwords");
    }
    if *auth_id == Authid::from(userid.clone()) {
        return Ok(());
    }
    if userid.realm() == "pam" && !access.is_superuser() {
        bail!("only superuser can edit pam credentials!");
    }
    access.check(&["access", "users"], PRIV_ACCESS_MODIFY)
}

#[api(
    access: { permission: &Permission::Anybody },
    returns: { type: pdm_api_types::permission_projection::PermissionProjection },
)]
/// Return the effective permission projection for this ticket session.
pub fn permission_projection(
    rpcenv: &dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<pdm_api_types::permission_projection::PermissionProjection, Error> {
    let access = Access::new(rpcenv, &app)?;
    if access.auth_id().is_token() {
        http_bail!(
            BAD_REQUEST,
            "API tokens must query /access/permissions?path=<path>"
        );
    }
    access.projection()
}

/// Check if a user is allowed to list someone's permissions.
fn check_list_permissions(access: &Access, whose: &Authid) -> Result<(), Error> {
    let who = access.auth_id();
    // Users can list their own permissions.
    if who == whose {
        return Ok(());
    }

    // Users can list permissions of their tokens:
    if whose.is_token() && &Authid::from(whose.user().clone()) == who {
        return Ok(());
    }

    let user_privs = access.privs(&["access"]);
    // Users with AUDIT on `/access` can list anyone's permissions.
    if user_privs & PRIV_ACCESS_AUDIT != 0 {
        return Ok(());
    }

    bail!("not allowed to list permissions of {}", whose);
}

#[api(
    input: {
        properties: {
            "auth-id": {
                type: Authid,
                optional: true,
            },
            path: {
                schema: ACL_PATH_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Anybody,
        description: "Requires Access.Audit on '/access', limited to own privileges otherwise.",
    },
    returns: {
        description: "Map of ACL path to Map of privilege to propagate bit",
        type: Object,
        properties: {},
        additional_properties: true,
    },
)]
/// List permissions of given or currently authenticated user / API token.
///
/// Optionally limited to specific path.
pub fn list_permissions(
    auth_id: Option<Authid>,
    path: Option<String>,
    rpcenv: &dyn RpcEnvironment,
    #[state] app: PdmApplication,
) -> Result<HashMap<String, HashMap<&'static str, bool>>, Error> {
    let access = Access::new(rpcenv, &app)?;

    let auth_id = match auth_id {
        Some(auth_id) => {
            check_list_permissions(&access, &auth_id)?;
            auth_id
        }
        None => access.auth_id().clone(),
    };

    fn populate_acl_paths(
        mut paths: HashSet<String>,
        node: AclTreeNode,
        path: &str,
    ) -> HashSet<String> {
        for (sub_path, child_node) in node.children {
            let sub_path = format!("{}/{}", path, &sub_path);
            paths = populate_acl_paths(paths, child_node, &sub_path);
            paths.insert(sub_path);
        }
        paths
    }

    let paths = match path {
        Some(path) => {
            let mut paths = HashSet::new();
            paths.insert(path);
            paths
        }
        None => {
            let mut paths = HashSet::new();

            let (acl_tree, _) = proxmox_access_control::acl::config()?;
            paths = populate_acl_paths(paths, acl_tree.root, "");

            // default paths, returned even if no ACL exists
            paths.insert("/".to_string());
            paths.insert("/access".to_string());
            paths.insert("/resource".to_string());
            paths.insert("/system".to_string());

            paths
        }
    };

    Ok(paths
        .into_iter()
        // path -> { priv_name -> propagate bool }
        .filter_map(|path| {
            let split_path = proxmox_access_control::acl::split_acl_path(path.as_str());
            let (privs, propagated_privs) = access
                .permissions()
                .lookup_privs_details(&auth_id, &split_path);

            if privs == 0 {
                None // Don't leak ACL paths where we don't have any privileges
            } else {
                // priv_name -> propagate
                let priv_map = PRIVILEGES
                    .iter()
                    .filter(|(_, value)| value & privs != 0)
                    .map(|(name, value)| (*name, value & propagated_privs != 0))
                    .collect();

                Some((path, priv_map))
            }
        })
        .collect())
}
