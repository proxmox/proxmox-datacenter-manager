use std::collections::BTreeMap;
use std::sync::OnceLock;

use http::Uri;
use serde::{Deserialize, Serialize};

use proxmox_schema::property_string::PropertyString;
use proxmox_schema::{ApiStringFormat, ApiType, Schema, StringSchema, Updater, api};
use proxmox_section_config::typed::ApiSectionDataEntry;
use proxmox_section_config::{SectionConfig, SectionConfigPlugin};

use crate::resource::RemoteStatus;
use crate::{Authid, HOST_OPTIONAL_PORT_FORMAT, RemoteMetricCollectionStatus};

pub const REMOTE_ID_SCHEMA: Schema = StringSchema::new("Remote ID.")
    .format(&crate::PROXMOX_SAFE_ID_FORMAT)
    .min_length(2)
    .max_length(32)
    .schema();

#[api(
    properties: {
        hostname: {
            format: &HOST_OPTIONAL_PORT_FORMAT,
        },
        "fingerprint": {
            type: String,
            format: &crate::FINGERPRINT_SHA256_FORMAT,
            optional: true,
        },
    },
    default_key: "hostname",
)]
/// A node and its certificate information.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct NodeUrl {
    /// The node address.
    pub hostname: String,

    /// Certificate fingerprint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

#[api]
/// The type of a remote entry.
#[derive(
    Clone, Copy, Default, Debug, Eq, PartialEq, Deserialize, Serialize, Ord, PartialOrd, Hash,
)]
#[serde(rename_all = "lowercase")]
pub enum RemoteType {
    /// A Proxmox VE node.
    #[default]
    Pve,
    /// A Proxmox Backup Server node.
    Pbs,
}

impl RemoteType {
    /// Package whose installed version identifies the product release.
    pub fn product_package(self) -> &'static str {
        match self {
            Self::Pve => "pve-manager",
            Self::Pbs => "proxmox-backup-server",
        }
    }

    pub fn default_port(&self) -> u16 {
        match self {
            RemoteType::Pve => 8006,
            RemoteType::Pbs => 8007,
        }
    }
}

serde_plain::derive_display_from_serialize!(RemoteType);
serde_plain::derive_fromstr_from_deserialize!(RemoteType);

/// Deadline for one remote onboarding operation, in seconds.
///
/// Onboarding talks to a remote that PDM has no working connection to yet, so a dropped packet or a
/// stalled remote holds the request until the deadline expires. The value is generous because the
/// wizard shows the remaining time and lets the user cancel earlier.
pub const REMOTE_ONBOARDING_TIMEOUT_SECS: u64 = 180;

/// The name of an API token to create on a remote when adding it.
pub const CREATE_TOKEN_SCHEMA: Schema = crate::PROXMOX_TOKEN_NAME_SCHEMA
    .unwrap_string_schema_cloned()
    .description("If given, create this token on the remote and use it.")
    .schema();

#[api(
    properties: {
        "id": { schema: REMOTE_ID_SCHEMA },
        "type": { type: RemoteType },
        "nodes": {
            type: Array,
            min_length: 1,
            items: {
                type: String,
                description: "A cluster node IP or hostname.",
                format: &ApiStringFormat::PropertyString(&NodeUrl::API_SCHEMA),
            },
        },
        folder: { schema: crate::folders::FOLDER_PATH_SCHEMA, optional: true },
        "web-url": {
            type: String,
            optional: true,
        },
    },
)]
/// The information required to connect to a remote instance.
#[derive(Clone, Debug, Deserialize, Serialize, Updater, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct Remote {
    #[serde(rename = "type")]
    #[updater(skip)]
    pub ty: RemoteType,

    /// An id for this entry.
    #[updater(skip)]
    pub id: String,

    /// A list of cluster node addresses.
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub nodes: Vec<PropertyString<NodeUrl>>,

    /// The auth id used to access this cluster.
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub authid: Authid,

    /// The access token's secret.
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub token: String,

    /// Configuration for the Web UI URL link generation.
    #[updater(serde(
        default,
        with = "serde_option_uri",
        skip_serializing_if = "Option::is_none"
    ))]
    #[updater(type = "Option<Uri>")]
    #[serde(
        default,
        with = "serde_option_uri",
        skip_serializing_if = "Option::is_none"
    )]
    pub web_url: Option<Uri>,

    /// Home folder. An unfiled remote inherits no folder grants.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub folder: Option<String>,

    /// Whether to disable this remote.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub disable: Option<bool>,
}

impl Remote {
    pub fn is_disabled(&self) -> bool {
        self.disable.unwrap_or(false)
    }
}

#[api(properties: { remote: { flatten: true, type: Remote } })]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// A remote in the list of remotes, with what was last learned about it.
pub struct ListedRemote {
    #[serde(flatten)]
    pub remote: Remote,
    /// Whether the remote is a cluster. Unknown until one of its endpoints answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<bool>,
}

impl std::ops::Deref for ListedRemote {
    type Target = Remote;

    fn deref(&self) -> &Self::Target {
        &self.remote
    }
}

#[api]
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
/// A property of a remote that can be deleted.
pub enum DeletableRemoteProperty {
    /// Delete the web-url property.
    WebUrl,
    /// Remove the remote from its folder.
    Folder,
    /// Delete the disable property.
    Disable,
}

impl ApiSectionDataEntry for Remote {
    const INTERNALLY_TAGGED: Option<&'static str> = Some("type");
    const SECION_CONFIG_USES_TYPE_KEY: bool = true;

    /// Get the `SectionConfig` configuration for this enum.
    fn section_config() -> &'static SectionConfig {
        static CONFIG: OnceLock<SectionConfig> = OnceLock::new();

        CONFIG.get_or_init(|| {
            let mut this = SectionConfig::new(&REMOTE_ID_SCHEMA).with_type_key("type");
            for ty in ["pve", "pbs"] {
                this.register_plugin(SectionConfigPlugin::new(
                    ty.to_string(),
                    Some("id".to_string()),
                    Remote::API_SCHEMA.unwrap_object_schema(),
                ));
            }
            this
        })
    }

    /// Maps an enum value to its type name.
    fn section_type(&self) -> &'static str {
        match self.ty {
            RemoteType::Pve => "pve",
            RemoteType::Pbs => "pbs",
        }
    }
}

#[api(
    properties: {
        "id": { schema: REMOTE_ID_SCHEMA },
        "type": { type: RemoteType },
    },
)]
/// The information required to connect to a remote instance.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct RemoteShadow {
    #[serde(rename = "type")]
    pub ty: RemoteType,

    /// An id for this entry.
    pub id: String,

    /// The access token's secret.
    pub token: String,
}

impl ApiSectionDataEntry for RemoteShadow {
    const INTERNALLY_TAGGED: Option<&'static str> = Some("type");
    const SECION_CONFIG_USES_TYPE_KEY: bool = true;

    /// Get the `SectionConfig` configuration for this enum.
    fn section_config() -> &'static SectionConfig {
        static CONFIG: OnceLock<SectionConfig> = OnceLock::new();

        CONFIG.get_or_init(|| {
            let mut this = SectionConfig::new(&REMOTE_ID_SCHEMA).with_type_key("type");
            for ty in ["pve", "pbs"] {
                this.register_plugin(SectionConfigPlugin::new(
                    ty.to_string(),
                    Some("id".to_string()),
                    RemoteShadow::API_SCHEMA.unwrap_object_schema(),
                ));
            }
            this
        })
    }

    /// Maps an enum value to its type name.
    fn section_type(&self) -> &'static str {
        match self.ty {
            RemoteType::Pve => "pve",
            RemoteType::Pbs => "pbs",
        }
    }
}

/// Since `Uri` does not directly support `serde`, we turn this into using FromStr/Display.
///
/// If we want to turn this into a property string, we can use a default_key, but may need to work
/// around the fact that urls may contain `=`, so the regular property string parser might not
/// realize it's supposed to use a default key.
mod serde_option_uri {
    use std::borrow::Cow;

    use http::Uri;
    use serde::Deserialize;

    pub fn serialize<S>(uri: &Option<Uri>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match uri {
            Some(uri) => serializer.serialize_str(&uri.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Uri>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;

        match <Option<Cow<str>>>::deserialize(deserializer)? {
            None => Ok(None),
            Some(uri) => uri.parse::<Uri>().map(Some).map_err(D::Error::custom),
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq, Deserialize, Serialize)]
/// Represents the outcome of TLS probing.
pub enum TlsProbeOutcome {
    /// The certificate is trusted with the given hostname/fingerprint
    TrustedCertificate,
    /// The certificate is untrusted with the given hostname/fingerprint
    UntrustedCertificate(proxmox_acme_api::CertificateInfo),
}

#[api(
    properties: {
        "remote": { schema: REMOTE_ID_SCHEMA },
    },
)]
/// The information required to connect to a remote instance.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct RemoteListEntry {
    /// An id for this entry.
    pub remote: String,
}

#[api(
    properties: {
        hostname: {
            format: &HOST_OPTIONAL_PORT_FORMAT,
        },
    },
)]
/// A configured endpoint of a remote that could not be reached.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct UnreachableEndpoint {
    /// The endpoint's hostname or address, as configured.
    pub hostname: String,
    /// The error of the last failed connection attempt.
    pub error: String,
}

#[api(
    properties: {
        collection: {
            type: RemoteMetricCollectionStatus,
            flatten: true,
        },
        "unreachable-endpoints": {
            type: Array,
            optional: true,
            items: { type: UnreachableEndpoint },
        },
        versions: {
            type: Object,
            properties: {},
            additional_properties: true,
            optional: true,
        },
        "same-cluster": {
            type: Array,
            optional: true,
            items: { schema: REMOTE_ID_SCHEMA },
        },
    },
)]
/// The status of a remote, from the data that was last collected from it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct RemoteStatusSummary {
    /// The connection status, from the last metric collection and the reachability of the
    /// endpoints, not the health of the remote.
    pub status: RemoteStatus,
    /// Metric collection state (`remote`, `error`, `last-collection`).
    #[serde(flatten)]
    pub collection: RemoteMetricCollectionStatus,
    /// Endpoints whose last connection attempt failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreachable_endpoints: Vec<UnreachableEndpoint>,
    /// The installed product version of each node.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub versions: BTreeMap<String, String>,
    /// The other remotes that reported the same cluster ID, so they manage the same cluster.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub same_cluster: Vec<String>,
}
