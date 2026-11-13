//! Basic API types used by most of the PDM code.

use std::collections::HashMap;

use const_format::concatcp;
use serde::{Deserialize, Serialize};

use proxmox_schema::api_types::{DNS_NAME_STR, IPRE_BRACKET_STR, PORT_REGEX_STR};
use proxmox_schema::{
    ApiStringFormat, ApiType, ArraySchema, BooleanSchema, IntegerSchema, ReturnType, Schema,
    StringSchema, Updater, api, const_regex,
};
use proxmox_time::parse_daily_duration;

mod acl;
pub use acl::*;

pub mod pbs;

pub mod pve;

mod node_config;
pub use node_config::*;

mod metric_collection;
pub use metric_collection::*;

mod remote_upid;
pub use remote_upid::*;

mod proxy;
pub use proxy::HTTP_PROXY_SCHEMA;

mod translation;
pub use translation::Translation;

pub use proxmox_apt_api_types::APTRepositoriesResult;
pub use proxmox_apt_api_types::APTUpdateInfo;

pub use proxmox_auth_api::types::{Authid, Userid};
pub use proxmox_auth_api::types::{
    PROXMOX_GROUP_ID_SCHEMA, PROXMOX_TOKEN_ID_SCHEMA, PROXMOX_TOKEN_NAME_SCHEMA,
};
pub use proxmox_auth_api::types::{Realm, RealmRef};
pub use proxmox_auth_api::types::{Tokenname, TokennameRef};
pub use proxmox_auth_api::types::{Username, UsernameRef};

pub use proxmox_schema::api_types::SAFE_ID_FORMAT as PROXMOX_SAFE_ID_FORMAT;
pub use proxmox_schema::api_types::SAFE_ID_REGEX as PROXMOX_SAFE_ID_REGEX;
pub use proxmox_schema::api_types::SAFE_ID_REGEX_STR as PROXMOX_SAFE_ID_REGEX_STR;
pub use proxmox_schema::api_types::{
    BLOCKDEVICE_DISK_AND_PARTITION_NAME_REGEX, BLOCKDEVICE_NAME_REGEX,
};
pub use proxmox_schema::api_types::{DNS_ALIAS_REGEX, DNS_NAME_OR_IP_REGEX, DNS_NAME_REGEX};
pub use proxmox_schema::api_types::{FINGERPRINT_SHA256_REGEX, SHA256_HEX_REGEX};
pub use proxmox_schema::api_types::{
    GENERIC_URI_REGEX, HOST_PORT_REGEX, HOSTNAME_REGEX, HTTP_URL_REGEX,
};
pub use proxmox_schema::api_types::{MULTI_LINE_COMMENT_REGEX, SINGLE_LINE_COMMENT_REGEX};
pub use proxmox_schema::api_types::{PASSWORD_REGEX, SYSTEMD_DATETIME_REGEX, UUID_REGEX};

pub use proxmox_schema::api_types::{CIDR_FORMAT, CIDR_REGEX};
pub use proxmox_schema::api_types::{CIDR_V4_FORMAT, CIDR_V4_REGEX};
pub use proxmox_schema::api_types::{CIDR_V6_FORMAT, CIDR_V6_REGEX};
pub use proxmox_schema::api_types::{IP_FORMAT, IP_REGEX, IPRE_STR};
pub use proxmox_schema::api_types::{IP_V4_FORMAT, IP_V4_REGEX, IPV4RE_STR};
pub use proxmox_schema::api_types::{IP_V6_FORMAT, IP_V6_REGEX, IPV6RE_STR};

pub use proxmox_schema::api_types::COMMENT_SCHEMA as SINGLE_LINE_COMMENT_SCHEMA;
pub use proxmox_schema::api_types::HOST_PORT_SCHEMA;
pub use proxmox_schema::api_types::HOSTNAME_SCHEMA;
pub use proxmox_schema::api_types::HTTP_URL_SCHEMA;
pub use proxmox_schema::api_types::MULTI_LINE_COMMENT_SCHEMA;
pub use proxmox_schema::api_types::NODE_SCHEMA;
pub use proxmox_schema::api_types::SINGLE_LINE_COMMENT_FORMAT;
pub use proxmox_schema::api_types::{
    BLOCKDEVICE_DISK_AND_PARTITION_NAME_SCHEMA, BLOCKDEVICE_NAME_SCHEMA,
};
pub use proxmox_schema::api_types::{CERT_FINGERPRINT_SHA256_SCHEMA, FINGERPRINT_SHA256_FORMAT};
pub use proxmox_schema::api_types::{DISK_ARRAY_SCHEMA, DISK_LIST_SCHEMA};
pub use proxmox_schema::api_types::{DNS_ALIAS_FORMAT, DNS_NAME_FORMAT, DNS_NAME_OR_IP_SCHEMA};
pub use proxmox_schema::api_types::{PASSWORD_FORMAT, PASSWORD_SCHEMA};
pub use proxmox_schema::api_types::{SERVICE_ID_SCHEMA, UUID_FORMAT};
pub use proxmox_schema::api_types::{SYSTEMD_DATETIME_FORMAT, TIME_ZONE_SCHEMA};

pub use proxmox_dns_api::FIRST_DNS_SERVER_SCHEMA;
pub use proxmox_dns_api::SEARCH_DOMAIN_SCHEMA;
pub use proxmox_dns_api::SECOND_DNS_SERVER_SCHEMA;
pub use proxmox_dns_api::THIRD_DNS_SERVER_SCHEMA;

pub use proxmox_config_digest::ConfigDigest;
pub use proxmox_config_digest::PROXMOX_CONFIG_DIGEST_SCHEMA;

pub use proxmox_acme_api::CertificateInfo;

#[macro_use]
mod user;
pub use user::*;

pub use proxmox_schema::upid::*;

mod openid;
pub use openid::*;

pub mod auto_installer;

pub mod ceph;

pub mod firewall;
pub mod folders;
pub mod permission_projection;

pub mod remotes;

pub mod remote_updates;

pub mod resource;

pub mod rrddata;

pub mod subscription;

pub mod sdn;

pub mod views;

pub mod acme;

const_regex! {
    // just a rough check - dummy acceptor is used before persisting
    pub OPENSSL_CIPHERS_REGEX = r"^[0-9A-Za-z_:, +!\-@=.]+$";


    pub HOST_OPTIONAL_PORT_REGEX = concatcp!(r"^(?:", DNS_NAME_STR, "|", IPRE_BRACKET_STR, ")(?::", PORT_REGEX_STR ,")?$");

    // FIXME: use from pve-api-types once exposed
    pub PVE_STORAGE_ID_REGEX = r"^(?i:[a-z][a-z0-9\-_.]*[a-z0-9])$";
}

pub const BLOCKDEVICE_NAME_FORMAT: ApiStringFormat =
    ApiStringFormat::Pattern(&BLOCKDEVICE_NAME_REGEX);

pub const HOSTNAME_FORMAT: ApiStringFormat = ApiStringFormat::Pattern(&HOSTNAME_REGEX);
pub const OPENSSL_CIPHERS_TLS_FORMAT: ApiStringFormat =
    ApiStringFormat::Pattern(&OPENSSL_CIPHERS_REGEX);
pub const HOST_PORT_FORMAT: ApiStringFormat = ApiStringFormat::Pattern(&HOST_PORT_REGEX);
pub const HOST_OPTIONAL_PORT_FORMAT: ApiStringFormat =
    ApiStringFormat::Pattern(&HOST_OPTIONAL_PORT_REGEX);
pub const HTTP_URL_FORMAT: ApiStringFormat = ApiStringFormat::Pattern(&HTTP_URL_REGEX);
pub const HOST_OPTIONAL_PORT_SCHEMA: Schema = StringSchema::new("A host with an optional port.")
    .format(&HOST_OPTIONAL_PORT_FORMAT)
    .schema();

pub const DAILY_DURATION_FORMAT: ApiStringFormat =
    ApiStringFormat::VerifyFn(|s| parse_daily_duration(s).map(drop));

pub const OPENSSL_CIPHERS_TLS_1_2_SCHEMA: Schema =
    StringSchema::new("OpenSSL cipher list used by the api server for TLS <= 1.2")
        .format(&OPENSSL_CIPHERS_TLS_FORMAT)
        .schema();

pub const OPENSSL_CIPHERS_TLS_1_3_SCHEMA: Schema =
    StringSchema::new("OpenSSL ciphersuites list used by the api server for TLS 1.3")
        .format(&OPENSSL_CIPHERS_TLS_FORMAT)
        .schema();

pub const PDM_PASSWORD_SCHEMA: Schema = StringSchema::new("User Password.")
    .format(&PASSWORD_FORMAT)
    .min_length(8)
    .max_length(64)
    .schema();

pub const REALM_ID_SCHEMA: Schema = StringSchema::new("Realm name.")
    .format(&PROXMOX_SAFE_ID_FORMAT)
    .min_length(2)
    .max_length(32)
    .schema();

pub const VIEW_ID_SCHEMA: Schema = StringSchema::new("View name.")
    .format(&PROXMOX_SAFE_ID_FORMAT)
    .min_length(2)
    .max_length(32)
    .schema();

pub const VMID_SCHEMA: Schema = IntegerSchema::new("A guest ID").minimum(1).schema();
pub const SNAPSHOT_NAME_SCHEMA: Schema = StringSchema::new("The name of the snapshot")
    .format(&PROXMOX_SAFE_ID_FORMAT)
    .max_length(40)
    .schema();

pub const EMAIL_SCHEMA: Schema = StringSchema::new("E-Mail Address.")
    .format(&SINGLE_LINE_COMMENT_FORMAT)
    .min_length(2)
    .max_length(64)
    .schema();

pub const PVE_STORAGE_ID_SCHEMA: Schema = StringSchema::new("Storage ID.")
    .format(&ApiStringFormat::Pattern(&PVE_STORAGE_ID_REGEX))
    .schema();

// Complex type definitions

#[api()]
#[derive(Default, Serialize, Deserialize, PartialEq, Clone)]
/// Storage space usage information.
pub struct StorageStatus {
    /// Total space (bytes).
    pub total: u64,
    /// Used space (bytes).
    pub used: u64,
    /// Available space (bytes).
    pub avail: u64,
}

#[api]
#[derive(Default, Serialize, Deserialize, PartialEq, Clone)]
/// Memory usage information.
pub struct MemoryStatus {
    /// Total memory size (bytes).
    pub total: u64,
    /// Used memory (bytes).
    pub used: u64,
    /// Available memory (bytes).
    pub avail: u64,
}

pub const PASSWORD_HINT_SCHEMA: Schema = StringSchema::new("Password hint.")
    .format(&SINGLE_LINE_COMMENT_FORMAT)
    .min_length(1)
    .max_length(64)
    .schema();

#[api()]
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
/// Node Power command type.
pub enum NodePowerCommand {
    /// Restart the server
    Reboot,
    /// Shutdown the server
    Shutdown,
}

pub const BULK_ACTION_GUESTS_SCHEMA: Schema =
    ArraySchema::new("The IDs of the guests to act on.", &VMID_SCHEMA)
        .min_length(1)
        .schema();

pub const BULK_ACTION_MAX_WORKERS_SCHEMA: Schema = IntegerSchema::new(
    "How many guests the remote handles at the same time, instead of its default.",
)
.minimum(1)
.maximum(64)
.schema();

pub const BULK_SHUTDOWN_FORCE_STOP_SCHEMA: Schema =
    BooleanSchema::new("Stop guests that do not shut down within the timeout.")
        .default(true)
        .schema();

pub const BULK_SHUTDOWN_TIMEOUT_SCHEMA: Schema = IntegerSchema::new(
    "How many seconds to wait for a guest to shut down, if its startup settings set no shutdown \
     timeout.",
)
.minimum(0)
.maximum(7200)
.default(180)
.schema();

pub const BULK_MIGRATE_ONLINE_SCHEMA: Schema = BooleanSchema::new(
    "Enable live migration for running virtual machines and restart migration for running \
     containers.",
)
.schema();

pub const BULK_MIGRATE_WITH_LOCAL_DISKS_SCHEMA: Schema =
    BooleanSchema::new("Enable live storage migration for local disks.").schema();

#[api]
/// The state of a task.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStateType {
    /// Ok
    OK,
    /// Warning
    Warning,
    /// Error
    Error,
    /// Unknown
    Unknown,
}

serde_plain::derive_display_from_serialize!(TaskStateType);

impl TaskStateType {
    /// Construct a new instance from a `&str`.
    pub fn new_from_str(status: &str) -> Self {
        if status == "unknown" || status.is_empty() {
            TaskStateType::Unknown
        } else if status == "OK" {
            TaskStateType::OK
        } else if status.starts_with("WARNINGS: ") {
            TaskStateType::Warning
        } else {
            TaskStateType::Error
        }
    }
}

#[api(
    properties: {
        upid: { schema: UPID::API_SCHEMA },
        node: { schema: NODE_SCHEMA },
    },
)]
#[derive(Clone, Serialize, Deserialize, PartialEq)]
/// Task properties.
pub struct TaskListItem {
    pub upid: String,
    /// The node name where the task is running on.
    pub node: String,
    /// The Unix PID
    pub pid: i64,
    /// The task start time (Epoch)
    pub pstart: u64,
    /// The task start time (Epoch)
    pub starttime: i64,
    /// Worker type (arbitrary ASCII string)
    pub worker_type: String,
    /// Worker ID (arbitrary ASCII string)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    /// The authenticated entity who started the task
    pub user: String,
    /// The task end time (Epoch)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endtime: Option<i64>,
    /// Task end status
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[api]
/// Count of tasks by status
#[derive(Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub struct TaskCount {
    /// The number of successful tasks
    pub ok: u64,
    /// The number of tasks with warnings
    pub warning: u64,
    /// The number of failed tasks
    pub error: u64,
    /// The number of tasks with an unknown status
    pub unknown: u64,
}

#[api{
    properties: {
        "by-type": {
            type: Object,
            properties: {},
            additional_properties: true,
        },
        "by-remote": {
            type: Object,
            properties: {},
            additional_properties: true,
        },
    },
}]
/// Lists the task status counts by type and by remote
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct TaskStatistics {
    /// A map of worker-types to status counts
    pub by_type: HashMap<String, TaskCount>,
    /// A map of remotes to status counts
    #[serde(default)]
    pub by_remote: HashMap<String, TaskCount>,
}

#[api(
    properties: {
        upid: { type: RemoteUpid },
        remote: { schema: remotes::REMOTE_ID_SCHEMA },
        node: { schema: NODE_SCHEMA },
        "guest-type": { type: firewall::GuestKind },
        vmid: { schema: VMID_SCHEMA },
        "target-remote": {
            schema: remotes::REMOTE_ID_SCHEMA,
            optional: true,
        },
        "target-node": {
            schema: NODE_SCHEMA,
            optional: true,
        },
    },
)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
/// A running migration of a guest.
pub struct RunningMigration {
    /// The UPID of the task of the migration.
    pub upid: RemoteUpid,
    /// The remote the guest is migrated away from.
    pub remote: String,
    /// The node the guest is migrated away from.
    pub node: String,
    /// The type of the guest.
    pub guest_type: firewall::GuestKind,
    /// The ID of the guest on the source remote.
    pub vmid: u32,
    /// The remote the guest is migrated to, if known and visible to the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_remote: Option<String>,
    /// The node the guest is migrated to, if known and visible to the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_node: Option<String>,
}

pub const NODE_TASKS_LIST_TASKS_RETURN_TYPE: ReturnType = ReturnType::new(
    false,
    &ArraySchema::new("A list of tasks.", &TaskListItem::API_SCHEMA).schema(),
);

#[api]
#[derive(Deserialize, Serialize, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
/// type of the realm
pub enum RealmType {
    /// The PAM realm
    Pam,
    /// The PDM realm
    Pdm,
    /// An OpenID Connect realm
    OpenId,
    /// An Active Directory realm
    Ad,
    /// An LDAP realm
    Ldap,
}

serde_plain::derive_display_from_serialize!(RealmType);
serde_plain::derive_fromstr_from_deserialize!(RealmType);

#[api(
    properties: {
        realm: {
            schema: REALM_ID_SCHEMA,
        },
        "type": {
            type: RealmType,
        },
        comment: {
            optional: true,
            schema: SINGLE_LINE_COMMENT_SCHEMA,
        },
    },
)]
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
/// Basic Information about a realm
pub struct BasicRealmInfo {
    pub realm: String,
    #[serde(rename = "type")]
    pub ty: RealmType,
    /// True if it is the default realm
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[api(
    properties: {
        realm: {
            schema: REALM_ID_SCHEMA,
        },
        "type": {
            type: RealmType,
        },
        comment: {
            optional: true,
            schema: SINGLE_LINE_COMMENT_SCHEMA,
        },
        "default": {
            optional: true,
            default: false,
        },
    }
)]
#[derive(Serialize, Deserialize, Updater, Clone)]
#[serde(rename_all = "kebab-case")]
/// Built-in PAM realm configuration properties.
pub struct PamRealmConfig {
    /// Realm name. Always "pam".
    #[updater(skip)]
    pub realm: String,
    /// Realm type. Always [`RealmType::Pam`].
    #[updater(skip)]
    #[serde(rename = "type")]
    pub ty: RealmType,
    /// Comment for this realm
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// True if you want this to be the default realm selected on login.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
}

impl Default for PamRealmConfig {
    fn default() -> Self {
        Self {
            realm: "pam".to_owned(),
            ty: RealmType::Pam,
            comment: Some("Linux PAM standard authentication".to_owned()),
            default: None,
        }
    }
}

#[api(
    properties: {
        realm: {
            schema: REALM_ID_SCHEMA,
        },
        "type": {
            type: RealmType,
        },
        comment: {
            optional: true,
            schema: SINGLE_LINE_COMMENT_SCHEMA,
        },
        "default": {
            optional: true,
            default: false,
        },
    }
)]
#[derive(Serialize, Deserialize, Updater, Clone)]
#[serde(rename_all = "kebab-case")]
/// Built-in Proxmox Datacenter Manager realm configuration properties.
pub struct PdmRealmConfig {
    /// Realm name. Always "pdm".
    #[updater(skip)]
    pub realm: String,
    /// Realm type. Always [`RealmType::Pdm`].
    #[updater(skip)]
    #[serde(rename = "type")]
    pub ty: RealmType,
    /// Comment for this realm
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// True if you want this to be the default realm selected on login.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
}

impl Default for PdmRealmConfig {
    fn default() -> Self {
        Self {
            realm: "pdm".to_owned(),
            ty: RealmType::Pdm,
            comment: Some("Proxmox Datacenter Manager authentication server".to_owned()),
            default: None,
        }
    }
}

#[api]
/// Guest configuration access.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Updater)]
#[serde(rename_all = "kebab-case")]
pub enum ConfigurationState {
    /// The configuration with pending values.
    #[default]
    Pending,

    /// the configuration with active values.
    Active,
}

impl ConfigurationState {
    /// This is how the PVE client uses it.
    pub fn current(self) -> Option<bool> {
        Some(match self {
            ConfigurationState::Active => true,
            ConfigurationState::Pending => false,
        })
    }
}

serde_plain::derive_display_from_serialize!(ConfigurationState);
serde_plain::derive_fromstr_from_deserialize!(ConfigurationState);

fn limit_default() -> u64 {
    50
}

#[api(
    properties: {
            start: {
                type: u64,
                description: "List tasks beginning from this offset.",
                default: 0,
                optional: true,
            },
            limit: {
                type: u64,
                description: "Only list this amount of tasks. (0 means no limit)",
                default: 50,
                optional: true,
            },
            running: {
                type: bool,
                description: "Only list running tasks.",
                optional: true,
                default: false,
            },
            errors: {
                type: bool,
                description: "Only list erroneous tasks.",
                optional:true,
                default: false,
            },
            userfilter: {
                optional: true,
                type: String,
                description: "Only list tasks from this user.",
            },
            since: {
                type: i64,
                description: "Only list tasks since this UNIX epoch.",
                optional: true,
            },
            until: {
                type: i64,
                description: "Only list tasks until this UNIX epoch.",
                optional: true,
            },
            typefilter: {
                optional: true,
                type: String,
                description: "Only list tasks whose type contains this.",
            },
            statusfilter: {
                optional: true,
                type: Array,
                description: "Only list tasks which have any one of the listed status.",
                items: {
                    type: TaskStateType,
                },
            },
    }
)]
/// Task filter settings
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct TaskFilters {
    #[serde(default)]
    pub start: u64,
    #[serde(default = "limit_default")]
    pub limit: u64,
    #[serde(default)]
    pub errors: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub userfilter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typefilter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statusfilter: Option<Vec<TaskStateType>>,
}

/// Uses the defaults of the API parameters.
impl Default for TaskFilters {
    fn default() -> Self {
        Self {
            start: 0,
            limit: limit_default(),
            errors: false,
            running: false,
            userfilter: None,
            since: None,
            until: None,
            typefilter: None,
            statusfilter: None,
        }
    }
}

/// The guest filter of the remote task list.
pub const REMOTE_TASK_VMID_SCHEMA: Schema = IntegerSchema::new(
    "Only list the tasks of the guest with this ID. Requires a remote, as guest IDs are unique \
    only within a remote.",
)
.minimum(1)
.schema();

pub const TASKLOG_START_PARAM_SCHEMA: Schema =
    proxmox_schema::IntegerSchema::new("Start at this line when reading the tasklog")
        .minimum(0)
        .default(0)
        .schema();

pub const TASKLOG_LIMIT_PARAM_SCHEMA: Schema = proxmox_schema::IntegerSchema::new(
    "The amount of lines to read from the tasklog. \
         Setting this parameter to 0 will return all lines until the end of the file.",
)
.minimum(0)
.default(50)
.schema();

pub const TASKLOG_DOWNLOAD_PARAM_SCHEMA: Schema = proxmox_schema::BooleanSchema::new(
    "Whether the tasklog file should be downloaded. \
        This parameter can't be used in conjunction with other parameters",
)
.default(false)
.schema();

#[api(
    properties: {
        latitude: {
            type: Number,
            minimum: -90.0,
            maximum: 90.0,
        },
        longitude: {
            type: Number,
            minimum: -180.0,
            maximum: 180.0,
        },
    },
)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// Represents a physical location
pub struct Location {
    #[serde(skip_serializing_if = "Option::is_none")]
    /// An optional short name/description of the location.
    pub name: Option<String>,
    /// The latitude of the location
    pub latitude: f64,
    /// The longitude of the location
    pub longitude: f64,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
/// Contains (cached) location information about a remote.
pub struct CachedLocationInfo {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    /// The locations of the individual nodes (if not all the same).
    pub node_locations: HashMap<String, Location>,
}

fn has_rfc3339_prefix(line: &[u8]) -> bool {
    matches!(
        (line.get(..25), line.get(25..27)),
        (Some(time), Some(b": "))
            if std::str::from_utf8(time)
                .is_ok_and(|time| proxmox_time::parse_rfc3339(time).is_ok())
    )
}

/// Strip a leading RFC 3339 time stamp and `": "` separator, as written by Proxmox Backup Server
/// for task log lines.
pub fn strip_rfc3339_prefix(line: &str) -> &str {
    match has_rfc3339_prefix(line.as_bytes()) {
        true => &line[27..],
        false => line,
    }
}

/// Strip a leading RFC 3339 time stamp and `b": "` separator from a raw task log line.
pub fn strip_rfc3339_prefix_bytes(line: &[u8]) -> &[u8] {
    match has_rfc3339_prefix(line) {
        true => &line[27..],
        false => line,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn strip_rfc3339_prefixes() {
        for (input, expected) in [
            (
                "2026-11-16T05:35:22+01:00: starting apt-get update",
                "starting apt-get update",
            ),
            (
                "Hit:1 http://deb.debian.org trixie",
                "Hit:1 http://deb.debian.org trixie",
            ),
            (
                "not a time stamp at all..: x",
                "not a time stamp at all..: x",
            ),
            ("äöüäöüäöüäöüäöü: multibyte", "äöüäöüäöüäöüäöü: multibyte"),
        ] {
            assert_eq!(super::strip_rfc3339_prefix(input), expected);
            assert_eq!(
                super::strip_rfc3339_prefix_bytes(input.as_bytes()),
                expected.as_bytes()
            );
        }
        assert_eq!(
            super::strip_rfc3339_prefix_bytes(b"\xff\xfe\xfd\xfc: invalid utf8"),
            b"\xff\xfe\xfd\xfc: invalid utf8"
        );
    }

    use super::*;

    /// Asserts that the API schema of a type accepts what a value of it serializes to, which fails
    /// if a field that is left out in the value is not optional in the schema.
    fn assert_schema_accepts<T: ApiType + Serialize>(value: &T) {
        let json = serde_json::to_value(value).expect("value serializes");
        if let Err(err) = T::API_SCHEMA.verify_json(&json) {
            panic!("schema does not accept {json}: {err}");
        }
    }

    // Values are built from JSON with only the required fields, so that they have the default of
    // every other field.
    fn from_json<T: serde::de::DeserializeOwned>(json: serde_json::Value) -> T {
        serde_json::from_value(json).expect("value deserializes")
    }

    #[test]
    fn omitted_fields_are_optional() {
        let guest = json!({
            "id": "qemu/100", "vmid": 100, "name": "guest", "node": "node1", "pool": "",
            "status": "stopped", "template": false, "uptime": 0,
            "cpu": 0.0, "maxcpu": 1.0, "mem": 0, "maxmem": 0, "disk": 0, "maxdisk": 0,
        });
        assert_schema_accepts(&from_json::<resource::PveQemuResource>(guest.clone()));
        assert_schema_accepts(&from_json::<resource::PveLxcResource>(guest));
        assert_schema_accepts(&from_json::<resource::RemoteResources>(
            json!({ "remote": "remote" }),
        ));
        assert_schema_accepts(&resource::ResourcesStatus::default());
        assert_schema_accepts(&resource::RemoteInfo::default());
        assert_schema_accepts(&from_json::<TaskListItem>(json!({
            "upid": "UPID:pdm:00000001:00000002:00000003:6900A000:logrotate::root@pam:",
            "node": "pdm",
            "pid": 1,
            "pstart": 2,
            "starttime": 1761648640,
            "worker_type": "logrotate",
            "user": "root@pam",
        })));
        assert_schema_accepts(&from_json::<pbs::TaskStatus>(json!({
            "node": "localhost",
            "pid": 1,
            "pstart": 2,
            "starttime": 1761648640,
            "status": "running",
            "type": "logrotate",
            "upid": "UPID:localhost:00000001:00000002:00000003:6900A000:logrotate::root@pam:",
            "user": "root@pam",
        })));
        assert_schema_accepts(&from_json::<firewall::RemoteFirewallStatus>(json!({
            "remote": "remote",
            "nodes": [],
        })));
        let fingerprint = ["0a"; 32].join(":");
        assert_schema_accepts(&from_json::<remotes::Remote>(json!({
            "type": "pve",
            "id": "remote",
            "nodes": ["pve1:8006", format!("hostname=10.0.0.2,fingerprint={fingerprint}")],
            "authid": "root@pam!pdm",
            "token": "secret",
        })));
        assert_schema_accepts(&from_json::<remote_updates::NodeUpdateSummary>(json!({
            "number-of-updates": 0, "last-refresh": 0, "status": "success",
        })));
        assert_schema_accepts(&subscription::RemoteNodeStatus::default());
        assert_schema_accepts(&from_json::<remotes::RemoteStatusSummary>(json!({
            "remote": "remote",
            "status": resource::RemoteStatus::Unknown,
        })));
        assert_schema_accepts(&from_json::<remotes::RemoteStatusSummary>(json!({
            "remote": "remote",
            "status": resource::RemoteStatus::Good,
            "last-collection": 1000,
            "versions": { "node1": "9.0.1" },
        })));
    }
}
