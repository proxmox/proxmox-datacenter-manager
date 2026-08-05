//! Implements all the methods under `/api2/json/auto-install/`.

use anyhow::{Context, Result, anyhow};
use http::StatusCode;
use std::collections::{BTreeMap, HashMap};

use pdm_api_types::PROXMOX_TOKEN_NAME_SCHEMA;
use pdm_api_types::{
    Authid, ConfigDigest, PRIV_SYS_AUDIT, PRIV_SYS_MODIFY, PROXMOX_CONFIG_DIGEST_SCHEMA,
    auto_installer::{
        AnswerToken, AnswerTokenCreateResult, AnswerTokenUpdateResult, AnswerTokenUpdater,
        DeletableAnswerTokenProperty, DeletablePreparedInstallationConfigProperty,
        INSTALLATION_UUID_SCHEMA, Installation, InstallationStatus,
        PREPARED_INSTALL_CONFIG_ID_SCHEMA, PreparedInstallationConfig,
        PreparedInstallationConfigCreateResult, PreparedInstallationConfigUpdateResult,
        PreparedInstallationConfigUpdater, TEMPLATE_COUNTER_NAME_REGEX, UDEV_FILTER_KEY_REGEX,
    },
};
use pdm_config::auto_install::types::PreparedInstallationSectionConfigWrapper;
use proxmox_installer_types::{
    SystemInfo,
    answer::{
        self, AutoInstallerConfig, PostNotificationHookInfo, ROOT_PASSWORD_SCHEMA,
        fetch::AnswerFetchData,
    },
    post_hook::PostHookInfo,
};
use proxmox_network_types::bond::{BondXmitHashPolicy, LinuxBondMode};
use proxmox_network_types::fqdn::Fqdn;
use proxmox_router::{
    ApiHandler, ApiMethod, ApiResponseFuture, Permission, Router, RpcEnvironment, SubdirMap,
    http_bail, list_subdirs_api_method,
};
use proxmox_schema::{
    AllOfSchema, ApiType, ParameterSchema, ReturnType, api, api_types::COMMENT_SCHEMA,
};
use proxmox_sortable_macro::sortable;
use proxmox_uuid::Uuid;

#[sortable]
const SUBDIR_INSTALLATION_PER_ID: SubdirMap = &sorted!([(
    "post-hook",
    &Router::new().post(&API_METHOD_HANDLE_POST_HOOK)
)]);

#[sortable]
const SUBDIRS: SubdirMap = &sorted!([
    ("answer", &Router::new().post(&API_METHOD_NEW_INSTALLATION)),
    (
        "installations",
        &Router::new().get(&API_METHOD_LIST_INSTALLATIONS).match_all(
            "uuid",
            &Router::new()
                .delete(&API_METHOD_DELETE_INSTALLATION)
                .subdirs(SUBDIR_INSTALLATION_PER_ID)
        )
    ),
    (
        "prepared",
        &Router::new()
            .get(&API_METHOD_LIST_PREPARED_ANSWERS)
            .post(&API_METHOD_CREATE_PREPARED_ANSWER)
            .match_all(
                "id",
                &Router::new()
                    .get(&API_METHOD_GET_PREPARED_ANSWER)
                    .put(&API_METHOD_UPDATE_PREPARED_ANSWER)
                    .delete(&API_METHOD_DELETE_PREPARED_ANSWER)
            )
    ),
    (
        "tokens",
        &Router::new()
            .get(&API_METHOD_LIST_TOKENS)
            .post(&API_METHOD_CREATE_TOKEN)
            .match_all(
                "id",
                &Router::new()
                    .put(&API_METHOD_UPDATE_TOKEN)
                    .delete(&API_METHOD_DELETE_TOKEN)
            )
    ),
]);

pub const ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(SUBDIRS))
    .subdirs(SUBDIRS);

const API_METHOD_NEW_INSTALLATION: ApiMethod = ApiMethod::new_full(
    &ApiHandler::AsyncHttpBodyParameters(&api_function_new_installation),
    ParameterSchema::AllOf(&AllOfSchema::new(
        r#"\
    Handles the system information of a new machine to install.

    See also
    <https://pve.proxmox.com/wiki/Automated_Installation#Answer_Fetched_via_HTTP>"#,
        &[&<AnswerFetchData as ApiType>::API_SCHEMA],
    )),
)
.returns(ReturnType::new(
    false,
    &<AutoInstallerConfig as ApiType>::API_SCHEMA,
))
.access(
    Some("Implemented through specialized bearer tokens."),
    &Permission::World,
)
.protected(false);

/// Implements the "upper" API handling for /auto-install/answer, most importantly
/// the authentication through secret tokens.
fn api_function_new_installation(
    parts: http::request::Parts,
    param: serde_json::Value,
    _info: &ApiMethod,
    _rpcenv: Box<dyn RpcEnvironment>,
) -> ApiResponseFuture {
    Box::pin(async move {
        let auth_header = parts
            .headers
            .get(http::header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default();

        let token_id = match verify_answer_authorization_header(auth_header) {
            Some(token_id) => token_id,
            None => {
                // Throttle on failure to slow down brute force attempts and to
                // smear out timing differences between the various reasons the
                // verification could fail (missing header, unknown id, wrong
                // secret, disabled or expired token).
                let jitter_ms = proxmox_sys::linux::random_data(2)
                    .ok()
                    .map(|b| u16::from_le_bytes([b[0], b[1]]) as u64)
                    .unwrap_or(0);
                tokio::time::sleep(std::time::Duration::from_millis(500 + jitter_ms / 64)).await;
                return Ok(http::Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .body(String::new().into())?);
            }
        };

        let response = serde_json::from_value::<AnswerFetchData>(param)
            .map_err(|err| anyhow!("failed to deserialize body: {err:?}"))
            .and_then(|data| new_installation(&token_id, data))
            .map_err(|err| err.to_string())
            .and_then(|result| serde_json::to_string(&result).map_err(|err| err.to_string()));

        match response {
            Ok(body) => Ok(http::Response::builder()
                .status(StatusCode::OK)
                .header(
                    http::header::CONTENT_TYPE,
                    "application/json; charset=utf-8",
                )
                .body(body.into())?),
            Err(err) => Ok(http::Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(format!("{err:#}").into())?),
        }
    })
}

/// Verifies the given `Authorization` HTTP header value whether
/// a) It matches the required format, i.e. Bearer <token-id>:<secret>
/// b) The token secret is known and verifies successfully.
///
/// # Parameters
///
/// * `header` - The value of the `Authorization` header sent by the client
fn verify_answer_authorization_header(header: &str) -> Option<String> {
    let (scheme, token) = header.split_once(' ').unwrap_or_default();
    if scheme.to_lowercase() != "bearer" {
        return None;
    }

    let _lock = pdm_config::auto_install::tokens_read_lock()
        .inspect_err(|err| log::error!("failed to lock auto-installer token config - {err:#}"))
        .ok()?;
    let (tokens, _) = pdm_config::auto_install::read_tokens().ok()?;

    let (id, secret) = token.split_once(':').unwrap_or_default();

    let token: AnswerToken = tokens.get(id)?.clone().into();
    if !token.is_active() {
        return None;
    }

    pdm_config::auto_install::verify_secret(id, secret).ok()?;

    Some(id.to_owned())
}

/// POST /auto-install/answer
///
/// Handles the system information of a new machine to install.
///
/// See also
/// <https://pve.proxmox.com/wiki/Automated_Installation#Answer_Fetched_via_HTTP>
///
/// Returns a auto-installer configuration if a matching one is found, otherwise errors out.
///
/// The system information data is saved in any case to make them easily inspectable.
fn new_installation(token_id: &String, payload: AnswerFetchData) -> Result<AutoInstallerConfig> {
    let _lock = pdm_config::auto_install::installations_write_lock()?;

    // Uuid::generate() is backed by uuid_generate(3), 122 bits of randomness;
    // a collision against any past installation is not realistic, so persist
    // the new record directly without scanning the directory first.
    let uuid = Uuid::generate();
    let timestamp_now = proxmox_time::epoch_i64();

    if let Some(config) = find_config(token_id, &payload.sysinfo)? {
        let status = if config.post_hook_base_url.is_some() {
            InstallationStatus::InProgress
        } else {
            InstallationStatus::AnswerSent
        };

        let mut answer = render_prepared_config(&config, &payload.sysinfo)?;

        // installers reject answers with options they do not know, refuse early with a clear error
        let required = answer.required_fetch_schema_version();
        let reported = payload.schema.version();
        if !installer_accepts_answer(reported, required) {
            let installation = Installation {
                uuid,
                received_at: timestamp_now,
                status: InstallationStatus::InstallerOutdated,
                info: payload.sysinfo,
                answer_id: Some(config.id.clone()),
                post_hook_data: None,
                post_hook_token: None,
            };
            pdm_config::auto_install::save_installation(&installation)?;

            let reported = reported
                .map(|(major, minor)| format!("{major}.{minor}"))
                .unwrap_or_else(|| "no valid version".to_owned());
            http_bail!(
                BAD_REQUEST,
                "the matching answer uses options this installer does not support - it requires \
                 answer fetch schema version {}.{}, but the installer reports {reported}; use a \
                 newer installer",
                required.0,
                required.1,
            );
        }

        // Generate a per-installation secret for authenticating the post-hook
        // callback. The UUID alone is not a credential as it travels through
        // the answer payload back to the installer; the secret is short-lived
        // and cleared once the callback succeeded.
        let post_hook_token = config
            .post_hook_base_url
            .is_some()
            .then(|| -> Result<String> { Ok(hex::encode(proxmox_sys::linux::random_data(16)?)) })
            .transpose()?;

        let installation = Installation {
            uuid: uuid.clone(),
            received_at: timestamp_now,
            status,
            info: payload.sysinfo,
            answer_id: Some(config.id.clone()),
            post_hook_data: None,
            post_hook_token: post_hook_token.clone(),
        };

        // Inject our custom post hook if the user defined a base url
        if let Some(base_url) = config.post_hook_base_url {
            answer.post_installation_webhook = Some(PostNotificationHookInfo {
                url: format!(
                    "{}/api2/json/auto-install/installations/{uuid}/post-hook",
                    base_url.trim_end_matches('/')
                ),
                cert_fingerprint: config.post_hook_cert_fp.clone(),
                auth_token: post_hook_token,
            });
        }

        increment_template_counters(&config.id)?;
        pdm_config::auto_install::save_installation(&installation)?;
        Ok(answer)
    } else {
        let installation = Installation {
            uuid: uuid.clone(),
            received_at: timestamp_now,
            status: InstallationStatus::NoAnswerFound,
            info: payload.sysinfo,
            answer_id: None,
            post_hook_data: None,
            post_hook_token: None,
        };

        pdm_config::auto_install::save_installation(&installation)?;
        http_bail!(NOT_FOUND, "no answer file found");
    }
}

#[api(
    returns: {
        description: "List of all automated installations.",
        type: Array,
        items: { type: Installation },
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_AUDIT, false),
    },
)]
/// GET /auto-install/installations
///
/// Get all automated installations.
fn list_installations(rpcenv: &mut dyn RpcEnvironment) -> Result<Vec<Installation>> {
    let _lock = pdm_config::auto_install::installations_read_lock()?;

    let (mut config, digest) = pdm_config::auto_install::read_installations()?;

    // The post-hook secret is on-disk state only, never expose it to API clients.
    for inst in &mut config {
        inst.post_hook_token = None;
    }

    rpcenv["digest"] = hex::encode(digest).into();
    Ok(config)
}

#[api(
    input: {
        properties: {
            uuid: {
                schema: INSTALLATION_UUID_SCHEMA,
            }
        },
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_MODIFY, false),
    },
)]
/// DELETE /auto-install/installations/{uuid}
///
/// Remove an installation entry.
fn delete_installation(uuid: Uuid) -> Result<()> {
    let _lock = pdm_config::auto_install::installations_write_lock()?;

    if !pdm_config::auto_install::remove_installation(&uuid.to_string())? {
        http_bail!(NOT_FOUND, "no such entry {uuid:?}");
    }
    Ok(())
}

#[api(
    returns: {
        description: "List of prepared auto-installer answer configurations.",
        type: Array,
        items: { type: PreparedInstallationConfig },
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_AUDIT, false),
    },
)]
/// GET /auto-install/prepared
///
/// Get all prepared auto-installer answer configurations.
async fn list_prepared_answers(
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<PreparedInstallationConfig>> {
    let (prepared, digest) = pdm_config::auto_install::read_prepared_answers()?;

    rpcenv["digest"] = hex::encode(digest).into();

    prepared.values().try_fold(
        Vec::with_capacity(prepared.len()),
        |mut v, p| -> Result<Vec<PreparedInstallationConfig>, anyhow::Error> {
            let mut p: PreparedInstallationConfig = p.clone().try_into()?;
            p.root_password_hashed = None;
            v.push(p);
            Ok(v)
        },
    )
}

#[api(
    input: {
        properties: {
            config: {
                type: PreparedInstallationConfig,
                flatten: true,
            },
            "root-password": {
                schema: ROOT_PASSWORD_SCHEMA,
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_MODIFY, false),
    },
    returns: {
        type: PreparedInstallationConfigCreateResult,
    },
)]
/// POST /auto-install/prepared
///
/// Creates a new prepared answer file.
async fn create_prepared_answer(
    mut config: PreparedInstallationConfig,
    root_password: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<PreparedInstallationConfigCreateResult> {
    let _lock = pdm_config::auto_install::prepared_answers_write_lock()?;
    let (mut prepared, _) = pdm_config::auto_install::read_prepared_answers()?;

    if prepared.contains_key(&config.id) {
        http_bail!(
            CONFLICT,
            "configuration with ID {} already exists",
            config.id
        );
    }

    if config.is_default {
        if let Some(PreparedInstallationSectionConfigWrapper::PreparedConfig(p)) = prepared
            .values()
            .find(|PreparedInstallationSectionConfigWrapper::PreparedConfig(p)| p.is_default)
        {
            http_bail!(
                CONFLICT,
                "configuration '{}' is already the default answer",
                p.id
            );
        }
    } else if config.target_filter.is_empty() {
        http_bail!(
            BAD_REQUEST,
            "non-default answer requires at least one target-filter entry, otherwise it can never match"
        );
    }

    if let Some(password) = root_password {
        config.root_password_hashed = Some(proxmox_sys::crypt::encrypt_pw(&password)?);
    } else if config.root_password_hashed.is_none() {
        http_bail!(
            BAD_REQUEST,
            "either `root-password` or `root-password-hashed` must be set"
        );
    }

    validate_udev_filter_map(&config.netdev_filter)?;
    validate_udev_filter_map(&config.disk_filter)?;
    validate_udev_filter_map(&config.bond_members_filter)?;
    validate_template_map(&config.template_counters)?;
    validate_advanced_network_config(&config)?;

    // generated only now, so that a refused request leaves no unused token behind
    let token = if config.authorized_tokens.is_empty() {
        let token = generate_token(&config.id, rpcenv)?;
        config.authorized_tokens.push(token.token.id.clone());
        Some(token)
    } else {
        None
    };

    prepared.insert(config.id.clone(), config.clone().try_into()?);
    pdm_config::auto_install::save_prepared_answers(&prepared)?;

    config.root_password_hashed = None;
    Ok(PreparedInstallationConfigCreateResult { config, token })
}

#[api(
    input: {
        properties: {
            id: {
                schema: PREPARED_INSTALL_CONFIG_ID_SCHEMA,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_AUDIT, false),
    },
)]
/// GET /auto-install/prepared/{id}
///
/// Retrieves a prepared auto-installer answer configuration.
async fn get_prepared_answer(id: String) -> Result<PreparedInstallationConfig> {
    let (prepared, _) = pdm_config::auto_install::read_prepared_answers()?;

    if let Some(PreparedInstallationSectionConfigWrapper::PreparedConfig(mut p)) =
        prepared.get(&id).cloned()
    {
        // Don't send the hashed password, the user cannot do anything with it anyway
        p.root_password_hashed = None;
        p.try_into()
    } else {
        http_bail!(NOT_FOUND, "no such prepared answer configuration: {id}");
    }
}

#[api(
    input: {
        properties: {
            id: {
                schema: PREPARED_INSTALL_CONFIG_ID_SCHEMA,
            },
            update: {
                type: PreparedInstallationConfigUpdater,
                flatten: true,
            },
            "root-password": {
                schema: ROOT_PASSWORD_SCHEMA,
                optional: true,
            },
            delete: {
                description: "List of properties to delete.",
                type: Array,
                optional: true,
                items: {
                    type: DeletablePreparedInstallationConfigProperty,
                }
            },
            digest: {
                optional: true,
                schema: PROXMOX_CONFIG_DIGEST_SCHEMA,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_MODIFY, false),
    },
    returns: {
        type: PreparedInstallationConfigCreateResult,
    },
)]
/// PUT /auto-install/prepared/{id}
///
/// Updates a prepared auto-installer answer configuration.
async fn update_prepared_answer(
    id: String,
    update: PreparedInstallationConfigUpdater,
    root_password: Option<String>,
    delete: Option<Vec<DeletablePreparedInstallationConfigProperty>>,
    digest: Option<ConfigDigest>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<PreparedInstallationConfigUpdateResult> {
    let _lock = pdm_config::auto_install::prepared_answers_write_lock()?;

    let (mut prepared, config_digest) = pdm_config::auto_install::read_prepared_answers()?;
    config_digest.detect_modification(digest.as_ref())?;

    if update.is_default.unwrap_or(false) {
        if let Some(PreparedInstallationSectionConfigWrapper::PreparedConfig(other)) =
            prepared.values().find(
                |PreparedInstallationSectionConfigWrapper::PreparedConfig(p)| {
                    p.is_default && p.id != id
                },
            )
        {
            http_bail!(
                CONFLICT,
                "configuration '{}' is already the default answer",
                other.id
            );
        }
    }

    let p = match prepared.get_mut(&id) {
        Some(PreparedInstallationSectionConfigWrapper::PreparedConfig(p)) => p,
        None => http_bail!(NOT_FOUND, "no such prepared answer configuration: {id}"),
    };

    if let Some(delete) = delete {
        for prop in delete {
            match prop {
                DeletablePreparedInstallationConfigProperty::TargetFilter => {
                    p.target_filter.clear();
                }
                DeletablePreparedInstallationConfigProperty::NetdevFilter => {
                    p.netdev_filter.clear();
                }
                DeletablePreparedInstallationConfigProperty::BondMembersFilter => {
                    p.bond_members_filter.clear();
                }
                DeletablePreparedInstallationConfigProperty::BondMode => {
                    p.bond_mode = None;
                }
                DeletablePreparedInstallationConfigProperty::BondHashPolicy => {
                    p.bond_hash_policy = None;
                }
                DeletablePreparedInstallationConfigProperty::VlanId => {
                    p.vlan_id = None;
                }
                DeletablePreparedInstallationConfigProperty::DiskFilter => {
                    p.disk_filter.clear();
                }
                DeletablePreparedInstallationConfigProperty::RootSshKeys => {
                    p.root_ssh_keys.clear();
                }
                DeletablePreparedInstallationConfigProperty::PostHookBaseUrl => {
                    p.post_hook_base_url = None;
                }
                DeletablePreparedInstallationConfigProperty::PostHookCertFp => {
                    p.post_hook_cert_fp = None;
                }
                DeletablePreparedInstallationConfigProperty::TemplateCounters => {
                    p.template_counters.clear();
                }
                DeletablePreparedInstallationConfigProperty::SubscriptionKey => {
                    p.subscription_key = None;
                }
            }
        }
    }

    // Destructuring makes sure we don't forget any member
    let PreparedInstallationConfigUpdater {
        authorized_tokens,
        is_default,
        target_filter,
        country,
        fqdn,
        use_dhcp_fqdn,
        keyboard,
        mailto,
        timezone,
        root_password_hashed,
        reboot_on_error,
        reboot_mode,
        root_ssh_keys,
        use_dhcp_network,
        cidr,
        gateway,
        dns,
        netdev_filter,
        netif_name_pinning_enabled,
        bond_enabled,
        bond_members_filter,
        bond_members_filter_match,
        bond_mode,
        bond_hash_policy,
        vlan_id,
        filesystem,
        disk_mode,
        disk_list,
        disk_filter,
        disk_filter_match,
        post_hook_base_url,
        post_hook_cert_fp,
        template_counters,
        subscription_key,
    } = update;

    let mut generate_new_token = false;
    if let Some(tokens) = authorized_tokens {
        generate_new_token = tokens.is_empty();
        p.authorized_tokens = tokens;
    }

    if let Some(is_default) = is_default {
        p.is_default = is_default;
    }

    if let Some(filter) = target_filter {
        **p.target_filter = filter;
    }

    if let Some(country) = country {
        p.country = country;
    }

    if let Some(fqdn) = fqdn {
        p.fqdn = fqdn;
    }

    if let Some(use_dhcp) = use_dhcp_fqdn {
        p.use_dhcp_fqdn = use_dhcp;
    }

    if let Some(keyboard) = keyboard {
        p.keyboard = keyboard;
    }

    if let Some(mailto) = mailto {
        p.mailto = mailto;
    }

    if let Some(timezone) = timezone {
        p.timezone = timezone;
    }

    if let Some(password) = root_password {
        p.root_password_hashed = Some(proxmox_sys::crypt::encrypt_pw(&password)?);
    } else if let Some(password) = root_password_hashed {
        p.root_password_hashed = Some(password);
    }

    if let Some(reboot_on_error) = reboot_on_error {
        p.reboot_on_error = reboot_on_error;
    }

    if let Some(reboot_mode) = reboot_mode {
        p.reboot_mode = reboot_mode;
    }

    if let Some(ssh_keys) = root_ssh_keys {
        p.root_ssh_keys = ssh_keys;
    }

    if let Some(use_dhcp) = use_dhcp_network {
        p.use_dhcp_network = use_dhcp;
    }

    if let Some(cidr) = cidr {
        p.cidr = Some(cidr);
    }

    if let Some(gateway) = gateway {
        p.gateway = Some(gateway);
    }

    if let Some(dns) = dns {
        p.dns = Some(dns);
    }

    if let Some(filter) = netdev_filter {
        validate_udev_filter_map(&filter)?;
        **p.netdev_filter = filter;
    }

    if let Some(enabled) = netif_name_pinning_enabled {
        p.netif_name_pinning_enabled = enabled;
    }

    if let Some(enabled) = bond_enabled {
        p.bond_enabled = enabled;
    }

    if let Some(filter) = bond_members_filter {
        validate_udev_filter_map(&filter)?;
        **p.bond_members_filter = filter;
    }

    if let Some(filter_match) = bond_members_filter_match {
        p.bond_members_filter_match = Some(filter_match);
    }

    if let Some(mode) = bond_mode {
        p.bond_mode = Some(mode);
    }

    if let Some(hash_policy) = bond_hash_policy {
        p.bond_hash_policy = Some(hash_policy);
    }

    if let Some(vid) = vlan_id {
        p.vlan_id = Some(vid);
    }

    if let Some(fs) = filesystem {
        *p.filesystem = fs;
    }

    if let Some(mode) = disk_mode {
        p.disk_mode = mode;
    }

    if let Some(list) = disk_list {
        p.disk_list = list;
    }

    if let Some(filter) = disk_filter {
        validate_udev_filter_map(&filter)?;
        **p.disk_filter = filter;
    }

    if let Some(filter_match) = disk_filter_match {
        p.disk_filter_match = Some(filter_match);
    }

    if let Some(url) = post_hook_base_url {
        p.post_hook_base_url = Some(url);
    }

    if let Some(fp) = post_hook_cert_fp {
        p.post_hook_cert_fp = Some(fp);
    }

    if let Some(counters) = template_counters {
        validate_template_map(&counters)?;
        **p.template_counters = counters;
    }

    if let Some(key) = subscription_key {
        p.subscription_key = Some(key);
    }

    if !p.is_default && p.target_filter.is_empty() {
        http_bail!(
            BAD_REQUEST,
            "non-default answer requires at least one target-filter entry, otherwise it can never match"
        );
    }

    let mut config: PreparedInstallationConfig = p.clone().try_into()?;
    validate_advanced_network_config(&config)?;

    // generated only now, so that a refused request leaves no unused token behind
    let mut new_token = None;
    if generate_new_token {
        let token = generate_token(&p.id, rpcenv)?;
        p.authorized_tokens.push(token.token.id.clone());
        config.authorized_tokens.push(token.token.id.clone());
        new_token = Some(token);
    }

    pdm_config::auto_install::save_prepared_answers(&prepared)?;

    config.root_password_hashed = None;
    Ok(PreparedInstallationConfigCreateResult {
        config,
        token: new_token,
    })
}

#[api(
    input: {
        properties: {
            id: {
                schema: PREPARED_INSTALL_CONFIG_ID_SCHEMA,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_MODIFY, false),
    },
)]
/// DELETE /auto-install/prepared/{id}
///
/// Deletes a prepared auto-installer answer configuration.
async fn delete_prepared_answer(id: String) -> Result<()> {
    let _lock = pdm_config::auto_install::prepared_answers_write_lock()?;

    let (mut prepared, _) = pdm_config::auto_install::read_prepared_answers()?;
    if prepared.remove(&id).is_none() {
        http_bail!(NOT_FOUND, "no such entry '{id:?}'");
    }

    pdm_config::auto_install::save_prepared_answers(&prepared)
}

fn validate_udev_filter_map(map: &BTreeMap<String, String>) -> Result<()> {
    for k in map.keys() {
        if !UDEV_FILTER_KEY_REGEX.is_match(k) {
            http_bail!(BAD_REQUEST, "invalid udev filter key: '{k}'");
        }
    }
    Ok(())
}

fn validate_advanced_network_config(config: &PreparedInstallationConfig) -> Result<()> {
    if let Err(err) = render_prepared_advanced_network_config(config) {
        http_bail!(BAD_REQUEST, "{err:#}");
    }
    Ok(())
}

fn validate_template_map(map: &BTreeMap<String, i32>) -> Result<()> {
    for (k, v) in map {
        if !TEMPLATE_COUNTER_NAME_REGEX.is_match(k) {
            http_bail!(BAD_REQUEST, "invalid template counter name: '{k}'");
        }
        // counters only ever increment from their seed, so a negative start is meaningless
        if *v < 0 {
            http_bail!(BAD_REQUEST, "template counter '{k}' must not be negative");
        }
    }
    Ok(())
}

#[api(
    input: {
        properties: {
            uuid: {
                schema: INSTALLATION_UUID_SCHEMA,
            },
            token: {
                type: String,
                description: "Per-installation token issued together with the answer.",
            },
            info: {
                type: PostHookInfo,
                flatten: true,
            }
        },
    },
    access: {
        description: "Authenticated through the per-installation token issued \
                      together with the answer.",
        permission: &Permission::World,
    },
)]
/// POST /auto-install/installations/{uuid}/post-hook
///
/// Handles the post-installation hook for all installations.
async fn handle_post_hook(uuid: Uuid, token: String, info: PostHookInfo) -> Result<()> {
    let _lock = pdm_config::auto_install::installations_write_lock()?;
    let (mut installations, _) = pdm_config::auto_install::read_installations()?;

    // Same generic error for unknown UUID, wrong status, already-handled hook,
    // or wrong token to avoid leaking which check failed.
    let not_found = || http_bail!(NOT_FOUND, "installation {uuid} not found");

    let install = match installations.iter_mut().find(|inst| {
        inst.uuid == uuid
            && inst.status == InstallationStatus::InProgress
            && inst.post_hook_data.is_none()
    }) {
        Some(install) => install,
        None => return not_found(),
    };

    let stored = install.post_hook_token.as_deref().unwrap_or_default();
    if stored.is_empty()
        || stored.len() != token.len()
        || !openssl::memcmp::eq(stored.as_bytes(), token.as_bytes())
    {
        return not_found();
    }

    install.status = InstallationStatus::Finished;
    install.post_hook_data = Some(info);
    install.post_hook_token = None;
    pdm_config::auto_install::save_installation(install)?;

    Ok(())
}

#[api(
    returns: {
        description: "List of tokens for authenticating automated installations requests.",
        type: Array,
        items: {
            type: AnswerToken,
        },
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_AUDIT, false),
    },
)]
/// GET /auto-install/tokens
///
/// Get all tokens that can be used for authenticating automated installations requests.
async fn list_tokens(rpcenv: &mut dyn RpcEnvironment) -> Result<Vec<AnswerToken>> {
    let (tokens, digest) = pdm_config::auto_install::read_tokens()?;

    rpcenv["digest"] = hex::encode(digest).into();

    Ok(tokens.values().map(|t| t.clone().into()).collect())
}

#[api(
    input: {
        properties: {
            id: {
                schema: PROXMOX_TOKEN_NAME_SCHEMA,
            },
            comment: {
                schema: COMMENT_SCHEMA,
                optional: true,
            },
            enabled: {
                type: bool,
                description: "Whether the token is enabled.",
                default: true,
                optional: true,
            },
            "expire-at": {
                type: Integer,
                description: "Token expiration date, in seconds since the epoch. '0' means no expiration.",
                default: 0,
                minimum: 0,
                optional: true,
            },
        },
    },
    returns: {
        type: AnswerTokenCreateResult,
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_MODIFY, false),
    },
    protected: true,
)]
/// POST /auto-install/tokens
///
/// Creates a new token for authenticating automated installations.
fn create_token(
    id: String,
    comment: Option<String>,
    enabled: Option<bool>,
    expire_at: Option<i64>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<AnswerTokenCreateResult> {
    let _lock = pdm_config::auto_install::tokens_write_lock()?;

    let authid = rpcenv
        .get_auth_id()
        .ok_or_else(|| anyhow!("no authid"))?
        .parse::<Authid>()?;

    let token = AnswerToken {
        id,
        created_by: authid.user().clone(),
        comment,
        enabled,
        expire_at,
    };
    let secret = Uuid::generate();

    pdm_config::auto_install::add_token(&token, &secret.to_string())
        .context("failed to create new token")?;

    Ok(AnswerTokenCreateResult {
        token,
        secret: secret.to_string(),
    })
}

#[api(
    input: {
        properties: {
            id: {
                schema: PROXMOX_TOKEN_NAME_SCHEMA,
            },
            update: {
                type: AnswerTokenUpdater,
                flatten: true,
            },
            delete: {
                type: Array,
                description: "List of properties to delete.",
                optional: true,
                items: {
                    type: DeletableAnswerTokenProperty,
                }
            },
            "regenerate-secret": {
                type: bool,
                description: "Whether to regenerate the current secret, invalidating the old one.",
                optional: true,
                default: false,
            },
            digest: {
                type: ConfigDigest,
                optional: true,
            },
        },
    },
    returns: {
        type: AnswerTokenUpdateResult,
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_MODIFY, false),
    },
    protected: true,
)]
/// PUT /auto-install/tokens/{id}
///
/// Updates an existing access token.
async fn update_token(
    id: String,
    update: AnswerTokenUpdater,
    delete: Option<Vec<DeletableAnswerTokenProperty>>,
    regenerate_secret: bool,
    digest: Option<ConfigDigest>,
) -> Result<AnswerTokenUpdateResult> {
    let _lock = pdm_config::auto_install::tokens_write_lock()?;
    let (tokens, config_digest) = pdm_config::auto_install::read_tokens()?;

    config_digest.detect_modification(digest.as_ref())?;

    let mut token: AnswerToken = match tokens.get(&id.to_string()).cloned() {
        Some(secret) => secret.into(),
        None => http_bail!(NOT_FOUND, "no such access token: {id}"),
    };

    if let Some(delete) = delete {
        for prop in delete {
            match prop {
                DeletableAnswerTokenProperty::Comment => token.comment = None,
                DeletableAnswerTokenProperty::ExpireAt => token.expire_at = None,
            }
        }
    }

    let AnswerTokenUpdater {
        comment,
        enabled,
        expire_at,
    } = update;

    if let Some(comment) = comment {
        token.comment = Some(comment);
    }

    if let Some(enabled) = enabled {
        token.enabled = Some(enabled);
    }

    if let Some(expire_at) = expire_at {
        token.expire_at = Some(expire_at);
    }

    if regenerate_secret {
        // If the user instructed to update secret, just delete + re-create the token and let
        // the config implementation handle updating the shadow
        pdm_config::auto_install::delete_token(&token.id)?;

        let secret = Uuid::generate().to_string();
        pdm_config::auto_install::add_token(&token, &secret)?;

        Ok(AnswerTokenUpdateResult {
            token,
            secret: Some(secret),
        })
    } else {
        pdm_config::auto_install::update_token(&token).context("failed to update token")?;

        Ok(AnswerTokenUpdateResult {
            token,
            secret: None,
        })
    }
}

#[api(
    input: {
        properties: {
            id: {
                schema: PROXMOX_TOKEN_NAME_SCHEMA,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["system", "auto-installation"], PRIV_SYS_MODIFY, false),
    },
    protected: true,
)]
/// DELETE /auto-install/tokens/{id}
///
/// Deletes a prepared auto-installer answer configuration.
///
/// If the token is currently in use by any prepared answer configuration, the deletion will fail.
async fn delete_token(id: String) -> Result<()> {
    // first check if the token is used anywhere
    let (prepared, _) = pdm_config::auto_install::read_prepared_answers()?;

    let used = prepared
        .values()
        .filter_map(|p| {
            let PreparedInstallationSectionConfigWrapper::PreparedConfig(p) = p;
            p.authorized_tokens.contains(&id).then(|| p.id.clone())
        })
        .collect::<Vec<String>>();

    if !used.is_empty() {
        http_bail!(
            CONFLICT,
            "token still in use by answer configurations: {}",
            used.join(", ")
        );
    }

    let _lock = pdm_config::auto_install::tokens_write_lock()?;
    pdm_config::auto_install::delete_token(&id)
}

/// Tries to find a prepared answer configuration matching the given target node system
/// information.
///
/// # Parameters
///
/// * `token_id` - ID of the authorization token.
/// * `info` - System information of the machine to be installed.
///
/// # Returns
///
/// * `Ok(Some(answer))` if a matching answer was found, containing the most specified answer that
///   matched.
/// * `Ok(None)` if no answer was matched and no default one exists, either.
/// * `Err(..)` if some error occurred.
fn find_config(
    token_id: &String,
    info: &proxmox_installer_types::SystemInfo,
) -> Result<Option<PreparedInstallationConfig>> {
    let info = serde_json::to_value(info)?;
    let (prepared, _) = pdm_config::auto_install::read_prepared_answers()?;

    let mut default_answer = None;
    let mut matched: Option<PreparedInstallationConfig> = None;
    // Iterate in the config's stable order. `values()` would deref to a HashMap and pick a random
    // winner across restarts when more than one answer matches; the first match in file order wins
    // instead, and we warn on any further match so an admin can disambiguate overlapping filters.
    for (_id, sc) in prepared.iter() {
        let PreparedInstallationSectionConfigWrapper::PreparedConfig(p) = sc;

        if !p.authorized_tokens.contains(token_id) {
            continue;
        }

        if p.is_default {
            // Save the default answer for later and use it if no other matched before that
            default_answer = Some(p.clone());
            continue;
        }

        if p.target_filter.is_empty() {
            // Not default answer and empty target filter, can never match
            continue;
        }

        let matched_all = p.target_filter.iter().all(|filter| {
            // Retrieve the value the key (aka. a JSON pointer) points to
            if let Some(value) = info.pointer(filter.0).and_then(|v| v.as_str()) {
                // .. and match it against the given value glob
                match glob::Pattern::new(filter.1) {
                    Ok(pattern) => pattern.matches(value),
                    _ => false,
                }
            } else {
                false
            }
        });

        if matched_all {
            match &matched {
                None => matched = Some(p.clone().try_into()?),
                Some(first) => {
                    log::warn!(
                        "multiple prepared answers match the request for token '{token_id}'; \
                         using '{}'",
                        first.id
                    );
                    break;
                }
            }
        }
    }

    if matched.is_some() {
        return Ok(matched);
    }

    // If no specific target filter(s) matched, return the default answer, if there is one
    default_answer.map(|a| a.try_into()).transpose()
}

/// Collects the bond and VLAN options of a prepared configuration into the corresponding answer
/// types and checks them.
fn render_prepared_advanced_network_config(
    conf: &PreparedInstallationConfig,
) -> Result<(
    Option<answer::NetworkBondOptions>,
    Option<answer::NetworkVlanOptions>,
)> {
    let bond = if conf.bond_enabled {
        if conf.bond_members_filter.is_empty() {
            anyhow::bail!("bonding requires a udev filter selecting the bond members");
        }

        let bond = answer::NetworkBondOptions {
            members: Vec::new(),
            filter: conf.bond_members_filter.clone(),
            filter_match: conf.bond_members_filter_match,
            mode: conf.bond_mode.unwrap_or(LinuxBondMode::ActiveBackup),
            hash_policy: conf.bond_hash_policy.unwrap_or(BondXmitHashPolicy::Layer2),
            primary_interface: None,
        };
        bond.verify()?;
        Some(bond)
    } else {
        None
    };

    // a DHCP lease is only valid on the network it was obtained on, so the installer only takes
    // over the VLAN of its installation environment then
    if conf.vlan_id.is_some() && conf.use_dhcp_network {
        anyhow::bail!("a VLAN tag can only be set with a static network configuration");
    }

    let vlan = conf.vlan_id.map(|vid| answer::NetworkVlanOptions { vid });
    if let Some(vlan) = &vlan {
        vlan.verify()?;
    }

    Ok((bond, vlan))
}

/// Renders a given [`PreparedInstallationConfig`] into the target [`AutoInstallerConfig`] struct.
///
/// Converts all types as needed and renders out MiniJinja templates in applicable fields.
/// Currently, templating is supported for the following fields:
///
/// * `fqdn`
/// * `mailto`
/// * `cidr`
/// * `dns`
/// * `gateway`
fn render_prepared_config(
    conf: &PreparedInstallationConfig,
    sysinfo: &SystemInfo,
) -> Result<AutoInstallerConfig> {
    use pdm_api_types::auto_installer::DiskSelectionMode;
    use proxmox_installer_types::answer::{Filesystem, FilesystemOptions};

    let jinja = minijinja::Environment::new();
    let mut context = serde_json::to_value(sysinfo)?;
    if let Some(obj) = context.as_object_mut() {
        for (k, v) in conf.template_counters.iter() {
            obj.insert(k.clone(), (*v).into());
        }
    }

    // All templated fields are semantically single-line strings. The template
    // strings themselves are admin-controlled, but the context is filled from
    // installer-supplied SystemInfo, so reject any rendered output that
    // contains characters which could confuse the receiving TOML/JSON parser
    // or smuggle additional keys into the answer.
    let render = |name: &str, tmpl: &str| -> Result<String> {
        let rendered = jinja.render_named_str(name, tmpl, &context)?;
        if rendered.chars().any(|c| c.is_control()) {
            anyhow::bail!("rendered '{name}' contains control characters");
        }
        Ok(rendered)
    };

    let fqdn = if conf.use_dhcp_fqdn {
        answer::FqdnConfig::from_dhcp(None)
    } else {
        let fqdn = render("fqdn", &conf.fqdn.to_string())?;
        answer::FqdnConfig::Simple(Fqdn::from(&fqdn)?)
    };

    let mailto = render("mailto", &conf.mailto)?;

    let global = answer::GlobalOptions {
        country: conf.country.clone(),
        fqdn: fqdn.into(),
        keyboard: conf.keyboard,
        mailto,
        timezone: conf.timezone.clone(),
        root_password: None,
        root_password_hashed: conf.root_password_hashed.clone(),
        reboot_on_error: conf.reboot_on_error,
        reboot_mode: conf.reboot_mode,
        root_ssh_keys: conf.root_ssh_keys.clone(),
        subscription_key: conf.subscription_key.clone(),
    };

    let network = {
        let interface_name_pinning = conf.netif_name_pinning_enabled.then_some(
            answer::NetworkInterfacePinningOptionsAnswer {
                enabled: true,
                mapping: HashMap::new(),
            },
        );

        let (bond, vlan) = render_prepared_advanced_network_config(conf)?;

        if conf.use_dhcp_network {
            answer::NetworkConfig::FromDhcp(answer::NetworkConfigFromDhcp {
                interface_name_pinning,
                bond,
            })
        } else {
            let cidr = conf
                .cidr
                .as_deref()
                .ok_or_else(|| anyhow!("no host address"))
                .and_then(|cidr| render("cidr", cidr))
                .and_then(|s| {
                    // require an explicit netmask; parsing would otherwise default to a /32
                    // (or /128), which is rarely what a templated host address intends
                    if !s.contains('/') {
                        anyhow::bail!("rendered 'cidr' {s:?} has no netmask, append e.g. /24");
                    }
                    s.parse()
                        .with_context(|| format!("rendered 'cidr' is not a valid CIDR: {s:?}"))
                })?;

            let dns = conf
                .dns
                .as_deref()
                .ok_or_else(|| anyhow!("no DNS server address"))
                .and_then(|dns| render("dns", dns))
                .and_then(|s| {
                    s.parse()
                        .with_context(|| format!("rendered 'dns' is not a valid IP address: {s:?}"))
                })?;

            let gateway = conf
                .gateway
                .as_deref()
                .ok_or_else(|| anyhow!("no gateway address"))
                .and_then(|gw| render("gateway", gw))
                .and_then(|s| {
                    s.parse().with_context(|| {
                        format!("rendered 'gateway' is not a valid IP address: {s:?}")
                    })
                })?;

            answer::NetworkConfig::FromAnswer(answer::NetworkConfigFromAnswer {
                cidr,
                dns,
                gateway,
                filter: conf.netdev_filter.clone(),
                interface_name_pinning,
                bond,
                vlan,
            })
        }
    };

    let (disk_list, filter) = if conf.disk_mode == DiskSelectionMode::Fixed {
        (conf.disk_list.clone(), BTreeMap::new())
    } else {
        (vec![], conf.disk_filter.clone())
    };

    let disks = answer::DiskSetup {
        filesystem: match conf.filesystem {
            FilesystemOptions::Ext4(_) => Filesystem::Ext4,
            FilesystemOptions::Xfs(_) => Filesystem::Xfs,
            FilesystemOptions::Zfs(_) => Filesystem::Zfs,
            FilesystemOptions::Btrfs(_) => Filesystem::Btrfs,
        },
        disk_list,
        filter,
        filter_match: conf.disk_filter_match,
        zfs: match conf.filesystem {
            FilesystemOptions::Zfs(opts) => Some(opts),
            _ => None,
        },
        lvm: match conf.filesystem {
            FilesystemOptions::Ext4(opts) | FilesystemOptions::Xfs(opts) => Some(opts),
            _ => None,
        },
        btrfs: match conf.filesystem {
            FilesystemOptions::Btrfs(opts) => Some(opts),
            _ => None,
        },
    };

    Ok(AutoInstallerConfig {
        global,
        network,
        disks,
        post_installation_webhook: None,
        first_boot: None,
    })
}

/// Returns whether an installer reporting the answer fetch schema version `reported` accepts all
/// options of an answer requiring version `required`.
fn installer_accepts_answer(reported: Option<(u32, u32)>, required: (u32, u32)) -> bool {
    // treat a malformed version like the oldest one PDM can serve
    reported.unwrap_or((1, 0)) >= required
}

/// Increments all counters of a given template by one.
///
/// # Parameters
///
/// `id` - ID of the template to update.
fn increment_template_counters(id: &str) -> Result<()> {
    let _lock = pdm_config::auto_install::prepared_answers_write_lock()?;
    let (mut prepared, _) = pdm_config::auto_install::read_prepared_answers()?;

    let conf = match prepared.get_mut(id) {
        Some(PreparedInstallationSectionConfigWrapper::PreparedConfig(p)) => p,
        None => http_bail!(NOT_FOUND, "no such prepared answer configuration: {id}"),
    };

    conf.template_counters
        .values_mut()
        .for_each(|v| *v = v.saturating_add(1));

    pdm_config::auto_install::save_prepared_answers(&prepared)?;
    Ok(())
}

fn generate_token(
    config_id: &str,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<AnswerTokenCreateResult> {
    let id = format!(
        "{}-{}",
        config_id,
        hex::encode(proxmox_sys::linux::random_data(4)?)
    );

    create_token(
        id.clone(),
        Some("Automatically generated.".to_owned()),
        Some(true),
        None,
        rpcenv,
    )
}

#[cfg(test)]
mod tests {
    use pdm_api_types::auto_installer::DiskSelectionMode;
    use proxmox_installer_types::{
        IsoInfo, NetworkInterface, ProductConfig, ProxmoxProduct, SystemDMI,
        answer::NetworkVlanOptions,
    };

    use super::*;

    fn config() -> PreparedInstallationConfig {
        PreparedInstallationConfig {
            id: "test".to_owned(),
            authorized_tokens: Vec::new(),
            // target filter
            is_default: false,
            target_filter: BTreeMap::new(),
            // global options
            country: "at".to_owned(),
            fqdn: "test.example.com".to_owned(),
            use_dhcp_fqdn: false,
            keyboard: answer::KeyboardLayout::default(),
            mailto: String::new(),
            timezone: "Europe/Vienna".to_owned(),
            root_password_hashed: None,
            reboot_on_error: false,
            reboot_mode: answer::RebootMode::default(),
            root_ssh_keys: Vec::new(),
            // network options
            use_dhcp_network: true,
            cidr: None,
            gateway: None,
            dns: None,
            netdev_filter: BTreeMap::new(),
            netif_name_pinning_enabled: true,
            bond_enabled: false,
            bond_members_filter: BTreeMap::new(),
            bond_members_filter_match: None,
            bond_mode: None,
            bond_hash_policy: None,
            vlan_id: None,
            // disk options
            filesystem: answer::FilesystemOptions::Ext4(answer::LvmOptions::default()),
            disk_mode: DiskSelectionMode::default(),
            disk_list: Vec::new(),
            disk_filter: BTreeMap::new(),
            disk_filter_match: None,
            // post hook
            post_hook_base_url: None,
            post_hook_cert_fp: None,
            // templating
            template_counters: BTreeMap::new(),
            // subscription
            subscription_key: None,
        }
    }

    fn static_network_config() -> PreparedInstallationConfig {
        PreparedInstallationConfig {
            use_dhcp_network: false,
            cidr: Some("192.0.2.10/24".to_owned()),
            gateway: Some("192.0.2.1".to_owned()),
            dns: Some("192.0.2.1".to_owned()),
            ..config()
        }
    }

    fn sysinfo() -> SystemInfo {
        SystemInfo {
            product: ProductConfig {
                fullname: "Proxmox VE".to_owned(),
                product: ProxmoxProduct::Pve,
                enable_btrfs: true,
            },
            iso: IsoInfo {
                release: "9.1".to_owned(),
                isorelease: "1".to_owned(),
            },
            dmi: SystemDMI {
                baseboard: HashMap::new(),
                chassis: HashMap::new(),
                system: HashMap::new(),
            },
            network_interfaces: vec![
                NetworkInterface {
                    link: "ens18".to_owned(),
                    mac: "ab:cd:ef:12:34:56".parse().unwrap(),
                },
                NetworkInterface {
                    link: "ens19".to_owned(),
                    mac: "12:34:56:ab:cd:ef".parse().unwrap(),
                },
            ],
        }
    }

    #[test]
    fn network_bond_and_vlan_unset_stays_disabled() {
        let prepared = render_prepared_config(&config(), &sysinfo()).unwrap();
        assert!(prepared.network.bond().is_none());
        assert!(prepared.network.vlan().is_none());
    }

    #[test]
    fn network_bond_renders_default_options() {
        let mut config = config();
        config.bond_enabled = true;
        config
            .bond_members_filter
            .insert("ID_NET_DRIVER".to_owned(), "igc".to_owned());

        let prepared = render_prepared_config(&config, &sysinfo()).unwrap();
        let bond = prepared.network.bond().unwrap();
        assert_eq!(bond.mode, LinuxBondMode::ActiveBackup);
        assert_eq!(bond.hash_policy, BondXmitHashPolicy::Layer2);
    }

    #[test]
    fn bond_options_without_members_filter_are_rejected() {
        let mut config = config();
        config.bond_enabled = true;

        let prepared = render_prepared_config(&config, &sysinfo());
        assert!(prepared.is_err());
        assert_eq!(
            prepared.unwrap_err().to_string(),
            "bonding requires a udev filter selecting the bond members"
        );
    }

    #[test]
    fn vlan_id_is_validated() {
        let mut config = static_network_config();
        let sysinfo = sysinfo();

        assert_eq!(
            render_prepared_config(&config, &sysinfo)
                .unwrap()
                .network
                .vlan(),
            None
        );

        config.vlan_id = Some(7);
        assert_eq!(
            render_prepared_config(&config, &sysinfo)
                .unwrap()
                .network
                .vlan(),
            Some(&NetworkVlanOptions { vid: 7 }),
        );

        // 1 is the untagged default PVID, thus not accepted
        config.vlan_id = Some(1);
        assert_eq!(
            render_prepared_config(&config, &sysinfo)
                .unwrap_err()
                .to_string(),
            "VLAN tag must be between 2 and 4094 inclusive, got 1"
        );
    }

    #[test]
    fn vlan_id_requires_static_network_config() {
        let mut config = config();
        config.vlan_id = Some(7);

        assert_eq!(
            render_prepared_config(&config, &sysinfo())
                .unwrap_err()
                .to_string(),
            "a VLAN tag can only be set with a static network configuration"
        );
    }

    #[test]
    fn bond_and_vlan_need_a_newer_fetch_schema() {
        let mut config = static_network_config();
        let sysinfo = sysinfo();
        assert_eq!(
            render_prepared_config(&config, &sysinfo)
                .unwrap()
                .required_fetch_schema_version(),
            (1, 0)
        );

        config.vlan_id = Some(7);
        assert_eq!(
            render_prepared_config(&config, &sysinfo)
                .unwrap()
                .required_fetch_schema_version(),
            (1, 1)
        );

        config.vlan_id = None;
        config.bond_enabled = true;
        config
            .bond_members_filter
            .insert("ID_NET_DRIVER".to_owned(), "igc".to_owned());
        assert_eq!(
            render_prepared_config(&config, &sysinfo)
                .unwrap()
                .required_fetch_schema_version(),
            (1, 1)
        );
    }

    #[test]
    fn answers_are_sent_to_installers_supporting_their_options() {
        assert!(installer_accepts_answer(Some((1, 0)), (1, 0)));
        assert!(installer_accepts_answer(Some((1, 1)), (1, 0)));
        assert!(installer_accepts_answer(Some((1, 1)), (1, 1)));
        assert!(installer_accepts_answer(Some((2, 0)), (1, 1)));
        assert!(installer_accepts_answer(None, (1, 0)));

        assert!(!installer_accepts_answer(Some((1, 0)), (1, 1)));
        assert!(!installer_accepts_answer(Some((1, 1)), (1, 2)));
        assert!(!installer_accepts_answer(None, (1, 1)));
    }
}
