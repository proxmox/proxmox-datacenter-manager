//! TFA management API.

use anyhow::{Context, Error};

use proxmox_access_control::CachedUserInfo;
use proxmox_router::{Permission, Router, RpcEnvironment, http_bail};
use proxmox_schema::api;
use proxmox_tfa::api::methods;

use pdm_api_types::{Authid, PASSWORD_SCHEMA, PRIV_ACCESS_AUDIT, PRIV_ACCESS_MODIFY, Userid};

use crate::auth::tfa::UserAccess;

pub const ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_TFA)
    .match_all("userid", &USER_ROUTER);

const USER_ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_USER_TFA)
    .post(&API_METHOD_ADD_TFA_ENTRY)
    .match_all("id", &ITEM_ROUTER);

const ITEM_ROUTER: Router = Router::new()
    .get(&API_METHOD_GET_TFA_ENTRY)
    .put(&API_METHOD_UPDATE_TFA_ENTRY)
    .delete(&API_METHOD_DELETE_TFA);

fn check_tfa_update_caller(authid: &Authid, userid: &Userid) -> Result<(), Error> {
    if authid.is_token() {
        http_bail!(FORBIDDEN, "API tokens cannot modify TFA settings");
    }

    if userid == Userid::root_userid() && authid != Authid::root_auth_id() {
        http_bail!(
            FORBIDDEN,
            "only the superuser can modify TFA settings of 'root@pam'"
        );
    }

    Ok(())
}

async fn tfa_update_auth(
    rpcenv: &mut dyn RpcEnvironment,
    userid: &Userid,
    password: Option<String>,
    must_exist: bool,
) -> Result<(), Error> {
    let authid: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;

    check_tfa_update_caller(&authid, userid)?;

    super::user_update_auth(rpcenv, userid, password, must_exist).await
}
#[api(
    protected: true,
    input: {
        properties: {},
    },
    access: {
        permission: &Permission::Anybody,
        description: "Returns all or just the logged-in user, depending on privileges.",
    },
    returns: {
        description: "The list tuples of user and TFA entries.",
        type: Array,
        items: { type: methods::TfaUser }
    },
)]
/// List user TFA configuration.
fn list_tfa(rpcenv: &mut dyn RpcEnvironment) -> Result<Vec<methods::TfaUser>, Error> {
    let authid: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let user_info = CachedUserInfo::new()?;

    let top_level_privs = user_info.lookup_privs(&authid, &["access", "users"]);
    let top_level_allowed = (top_level_privs & PRIV_ACCESS_AUDIT) != 0;

    let _lock = crate::auth::tfa::read_lock()?;
    let tfa_data = crate::auth::tfa::read()?;
    methods::list_tfa(&tfa_data, authid.user().as_str(), top_level_allowed)
}

#[api(
    protected: true,
    input: {
        properties: { userid: { type: Userid } },
    },
    access: {
        permission: &Permission::Or(&[
            &Permission::Privilege(&["access", "users"], PRIV_ACCESS_AUDIT, false),
            &Permission::UserParam("userid"),
        ]),
    },
    returns: {
        type: Array,
        description: "A list of TFA entries for a user.",
        items: {
            type: methods::TypedTfaInfo,
        }
    }
)]
/// List the TFA entries of a user.
fn list_user_tfa(userid: Userid) -> Result<Vec<methods::TypedTfaInfo>, Error> {
    let _lock = crate::auth::tfa::read_lock()?;

    methods::list_user_tfa(&crate::auth::tfa::read()?, userid.as_str())
}

#[api(
    protected: true,
    input: {
        properties: {
            userid: { type: Userid },
            id: { description: "the tfa entry id" }
        },
    },
    access: {
        permission: &Permission::Or(&[
            &Permission::Privilege(&["access", "users"], PRIV_ACCESS_AUDIT, false),
            &Permission::UserParam("userid"),
        ]),
    },
    returns: {
        type: methods::TypedTfaInfo,
    }
)]
/// Get a single TFA entry.
fn get_tfa_entry(userid: Userid, id: String) -> Result<methods::TypedTfaInfo, Error> {
    let _lock = crate::auth::tfa::read_lock()?;

    match methods::get_tfa_entry(&crate::auth::tfa::read()?, userid.as_str(), &id) {
        Some(entry) => Ok(entry),
        None => http_bail!(NOT_FOUND, "no such tfa entry: {}/{}", userid, id),
    }
}

#[api(
    protected: true,
    input: {
        properties: {
            userid: { type: Userid },
            id: {
                description: "the tfa entry id",
            },
            password: {
                schema: PASSWORD_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Or(&[
            &Permission::Privilege(&["access", "users"], PRIV_ACCESS_MODIFY, false),
            &Permission::UserParam("userid"),
        ]),
    },
)]
/// Delete a single TFA entry.
async fn delete_tfa(
    userid: Userid,
    id: String,
    password: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    tfa_update_auth(rpcenv, &userid, password, false).await?;

    let _lock = crate::auth::tfa::write_lock()?;

    let mut data = crate::auth::tfa::read()?;

    match methods::delete_tfa(&mut data, userid.as_str(), &id) {
        Ok(_) => (),
        Err(methods::EntryNotFound) => {
            http_bail!(NOT_FOUND, "no such tfa entry: {}/{}", userid, id)
        }
    }

    crate::auth::tfa::write(&data)?;

    Ok(())
}

#[api(
    protected: true,
    input: {
        properties: {
            userid: { type: Userid },
            description: {
                description: "A description to distinguish multiple entries from one another",
                type: String,
                max_length: 255,
                optional: true,
            },
            "type": { type: methods::TfaType },
            totp: {
                description: "A totp URI.",
                optional: true,
            },
            value: {
                description:
            "The current value for the provided totp URI, or a Webauthn/U2F challenge response",
                optional: true,
            },
            challenge: {
                description: "When responding to a u2f challenge: the original challenge string",
                optional: true,
            },
            password: {
                schema: PASSWORD_SCHEMA,
                optional: true,
            },
        },
    },
    returns: { type: methods::TfaUpdateInfo },
    access: {
        permission: &Permission::Or(&[
            &Permission::Privilege(&["access", "users"], PRIV_ACCESS_MODIFY, false),
            &Permission::UserParam("userid"),
        ]),
    },
)]
/// Add a TFA entry to the user.
#[allow(clippy::too_many_arguments)]
async fn add_tfa_entry(
    userid: Userid,
    description: Option<String>,
    totp: Option<String>,
    value: Option<String>,
    challenge: Option<String>,
    password: Option<String>,
    r#type: methods::TfaType,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<methods::TfaUpdateInfo, Error> {
    tfa_update_auth(rpcenv, &userid, password, true).await?;

    let _lock = crate::auth::tfa::write_lock()?;

    let mut data = crate::auth::tfa::read()?;
    let out = methods::add_tfa_entry(
        &mut data,
        &UserAccess,
        userid.as_str(),
        description,
        totp,
        value,
        challenge,
        r#type,
        None,
    )?;
    crate::auth::tfa::write(&data)?;
    Ok(out)
}

#[api(
    protected: true,
    input: {
        properties: {
            userid: { type: Userid },
            id: {
                description: "the tfa entry id",
            },
            description: {
                description: "A description to distinguish multiple entries from one another",
                type: String,
                max_length: 255,
                optional: true,
            },
            enable: {
                description: "Whether this entry should currently be enabled or disabled",
                optional: true,
            },
            password: {
                schema: PASSWORD_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Or(&[
            &Permission::Privilege(&["access", "users"], PRIV_ACCESS_MODIFY, false),
            &Permission::UserParam("userid"),
        ]),
    },
)]
/// Update user's TFA entry description.
async fn update_tfa_entry(
    userid: Userid,
    id: String,
    description: Option<String>,
    enable: Option<bool>,
    password: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    tfa_update_auth(rpcenv, &userid, password, true).await?;

    let _lock = crate::auth::tfa::write_lock()?;

    let mut data = crate::auth::tfa::read()?;
    match methods::update_tfa_entry(&mut data, userid.as_str(), &id, description, enable) {
        Ok(()) => (),
        Err(methods::EntryNotFound) => http_bail!(NOT_FOUND, "no such entry: {}/{}", userid, id),
    }
    crate::auth::tfa::write(&data)?;
    Ok(())
}

#[cfg(test)]
mod test {
    use pdm_api_types::{Authid, Userid};

    use super::check_tfa_update_caller;

    #[test]
    fn tfa_update_caller_restrictions() {
        let root_user: Userid = "root@pam".parse().unwrap();
        let alice_user: Userid = "alice@pdm".parse().unwrap();
        let root_auth: Authid = "root@pam".parse().unwrap();
        let admin_auth: Authid = "admin@pdm".parse().unwrap();
        let root_token: Authid = "root@pam!tok".parse().unwrap();
        let admin_token: Authid = "admin@pdm!tok".parse().unwrap();

        assert!(check_tfa_update_caller(&root_auth, &root_user).is_ok());
        assert!(check_tfa_update_caller(&root_auth, &alice_user).is_ok());
        assert!(check_tfa_update_caller(&admin_auth, &alice_user).is_ok());

        assert!(check_tfa_update_caller(&admin_auth, &root_user).is_err());
        assert!(check_tfa_update_caller(&root_token, &root_user).is_err());
        assert!(check_tfa_update_caller(&root_token, &alice_user).is_err());
        assert!(check_tfa_update_caller(&admin_token, &alice_user).is_err());
    }
}
