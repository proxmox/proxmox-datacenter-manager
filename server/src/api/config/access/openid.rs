/// Configure OpenId realms
use anyhow::Error;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use proxmox_router::{Permission, Router, RpcEnvironment, http_bail};
use proxmox_schema::{api, param_bail};

use pdm_api_types::ConfigDigest;
use pdm_api_types::{
    OpenIdRealmConfig, OpenIdRealmConfigUpdater, PRIV_REALM_ALLOCATE, PRIV_SYS_AUDIT,
    REALM_ID_SCHEMA,
};
use pdm_config::domains;

#[api(
    input: {
        properties: {},
    },
    returns: {
        description: "List of configured OpenId realms.",
        type: Array,
        items: { type: OpenIdRealmConfig },
    },
    access: {
        permission: &Permission::Privilege(&["access", "domains"], PRIV_REALM_ALLOCATE, false),
    },
)]
/// List configured OpenId realms
pub fn list_openid_realms(
    _param: Value,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<OpenIdRealmConfig>, Error> {
    let (config, digest) = domains::config()?;

    let list = config.convert_to_typed_array("openid")?;

    rpcenv["digest"] = hex::encode(digest).into();

    Ok(list)
}

#[api(
    protected: true,
    input: {
        properties: {
            config: {
                type: OpenIdRealmConfig,
                flatten: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["access", "domains"], PRIV_REALM_ALLOCATE, false),
    },
)]
/// Create a new OpenId realm
pub fn create_openid_realm(config: OpenIdRealmConfig) -> Result<(), Error> {
    let _lock = domains::lock_config()?;

    let (mut domains, _digest) = domains::config()?;

    if domains::exists(&domains, &config.realm) {
        param_bail!("realm", "realm '{}' already exists.", config.realm);
    }

    if let Some(true) = config.default {
        domains::unset_default_realm(&mut domains)?;
    }

    domains.set_data(&config.realm, "openid", &config)?;

    domains::save_config(&domains)?;

    Ok(())
}

#[api(
    protected: true,
    input: {
        properties: {
            realm: {
                schema: REALM_ID_SCHEMA,
            },
            digest: {
                optional: true,
                type: ConfigDigest,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["access", "domains"], PRIV_REALM_ALLOCATE, false),
    },
)]
/// Remove a OpenID realm configuration
pub fn delete_openid_realm(
    realm: String,
    digest: Option<ConfigDigest>,
    _rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let _lock = domains::lock_config()?;

    let (mut domains, expected_digest) = domains::config()?;
    expected_digest.detect_modification(digest.as_ref())?;

    match domains.sections.get(&realm) {
        Some((ty, _)) if ty == "openid" => {}
        Some(_) => http_bail!(BAD_REQUEST, "realm '{realm}' is not an OpenID realm"),
        None => http_bail!(NOT_FOUND, "realm '{realm}' does not exist."),
    }
    domains.sections.remove(&realm);

    domains::save_config(&domains)?;

    Ok(())
}

#[api(
    input: {
        properties: {
            realm: {
                schema: REALM_ID_SCHEMA,
            },
        },
    },
    returns:  { type: OpenIdRealmConfig },
    access: {
        permission: &Permission::Privilege(&["access", "domains"], PRIV_SYS_AUDIT, false),
    },
)]
/// Read the OpenID realm configuration
pub fn read_openid_realm(
    realm: String,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<OpenIdRealmConfig, Error> {
    let (domains, digest) = domains::config()?;

    let config = domains.lookup("openid", &realm)?;
    rpcenv["digest"] = hex::encode(digest).into();

    Ok(config)
}

#[api()]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
/// Deletable property name
pub enum DeletableProperty {
    /// Delete the client key.
    ClientKey,
    /// Delete the comment property.
    Comment,
    /// Delete the default property.
    Default,
    /// Delete the autocreate property
    Autocreate,
    /// Delete the scopes property
    Scopes,
    /// Delete the prompt property
    Prompt,
    /// Delete the acr_values property
    AcrValues,
    /// Delete the audiences property
    Audiences,
}

#[api(
    protected: true,
    input: {
        properties: {
            realm: {
                schema: REALM_ID_SCHEMA,
            },
            update: {
                type: OpenIdRealmConfigUpdater,
                flatten: true,
            },
            delete: {
                description: "List of properties to delete.",
                type: Array,
                optional: true,
                items: {
                    type: DeletableProperty,
                }
            },
            digest: {
                optional: true,
                type: ConfigDigest,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["access", "domains"], PRIV_REALM_ALLOCATE, false),
    },
)]
/// Update an OpenID realm configuration
pub fn update_openid_realm(
    realm: String,
    update: OpenIdRealmConfigUpdater,
    delete: Option<Vec<DeletableProperty>>,
    digest: Option<ConfigDigest>,
    _rpcenv: &mut dyn RpcEnvironment,
) -> Result<(), Error> {
    let _lock = domains::lock_config()?;

    let (mut domains, expected_digest) = domains::config()?;
    expected_digest.detect_modification(digest.as_ref())?;

    let mut config: OpenIdRealmConfig = domains.lookup("openid", &realm)?;

    if let Some(delete) = delete {
        for delete_prop in delete {
            match delete_prop {
                DeletableProperty::ClientKey => {
                    config.client_key = None;
                }
                DeletableProperty::Comment => {
                    config.comment = None;
                }
                DeletableProperty::Default => {
                    config.default = None;
                }
                DeletableProperty::Autocreate => {
                    config.autocreate = None;
                }
                DeletableProperty::Scopes => {
                    config.scopes = None;
                }
                DeletableProperty::Prompt => {
                    config.prompt = None;
                }
                DeletableProperty::AcrValues => {
                    config.acr_values = None;
                }
                DeletableProperty::Audiences => {
                    config.audiences = None;
                }
            }
        }
    }

    if let Some(comment) = update.comment {
        let comment = comment.trim().to_string();
        if comment.is_empty() {
            config.comment = None;
        } else {
            config.comment = Some(comment);
        }
    }

    match update.default {
        Some(true) => {
            domains::unset_default_realm(&mut domains)?;
            config.default = Some(true);
        }
        Some(false) => config.default = None,
        None => (),
    }

    if let Some(issuer_url) = update.issuer_url {
        config.issuer_url = issuer_url;
    }
    if let Some(client_id) = update.client_id {
        config.client_id = client_id;
    }

    if update.client_key.is_some() {
        config.client_key = update.client_key;
    }
    if update.autocreate.is_some() {
        config.autocreate = update.autocreate;
    }
    if update.scopes.is_some() {
        config.scopes = update.scopes;
    }
    if update.prompt.is_some() {
        config.prompt = update.prompt;
    }
    if update.acr_values.is_some() {
        config.acr_values = update.acr_values;
    }
    if update.audiences.is_some() {
        config.audiences = update.audiences;
    }

    domains.set_data(&realm, "openid", &config)?;

    domains::save_config(&domains)?;

    Ok(())
}

const ITEM_ROUTER: Router = Router::new()
    .get(&API_METHOD_READ_OPENID_REALM)
    .put(&API_METHOD_UPDATE_OPENID_REALM)
    .delete(&API_METHOD_DELETE_OPENID_REALM);

pub const ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_OPENID_REALMS)
    .post(&API_METHOD_CREATE_OPENID_REALM)
    .match_all("realm", &ITEM_ROUTER);
