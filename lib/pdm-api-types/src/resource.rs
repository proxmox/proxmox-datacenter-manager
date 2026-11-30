use std::convert::Infallible;

use anyhow::{Error, bail};
use serde::{Deserialize, Serialize};

use proxmox_schema::{
    ApiStringFormat, ApiType, EnumEntry, OneOfSchema, Schema, StringSchema, api, parse_boolean,
};

use super::remotes::{REMOTE_ID_SCHEMA, RemoteType};
use super::{MemoryStatus, StorageStatus};

use pbs_api_types::{DataStoreMountStatus, GarbageCollectionStatus, UPID};
use pve_api_types::ClusterResourceNetworkType;

/// High PBS datastore usage threshold
pub const PBS_DATASTORE_HIGH_USAGE_THRESHOLD: f64 = 0.80;

#[api(
    "id-property": "id",
    "id-schema": {
        type: String,
        description: "Resource ID",
    },
)]
/// A resource entry.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
#[serde(tag = "type")]
pub enum Resource {
    /// Storage resource in PVE.
    PveStorage(PveStorageResource),
    /// QEMU guest resource in PVE.
    PveQemu(PveQemuResource),
    /// LXC guest resource in PVE.
    PveLxc(PveLxcResource),
    /// A PVE node.
    PveNode(PveNodeResource),
    /// Network in PVE.
    PveNetwork(PveNetworkResource),
    /// A PBS node.
    PbsNode(PbsNodeResource),
    /// Datastore on a PBS node.
    PbsDatastore(PbsDatastoreResource),
}

impl Resource {
    /// Returns the local ID, not a globally unique one, e.g.
    /// `qemu/<vmid>`
    pub fn id(&self) -> String {
        self.as_resource_view().id()
    }

    /// Returns the PDM global ID for the resource, e.g.
    /// `remote/<remote-id>/guest/<vmid>`
    pub fn global_id(&self) -> &str {
        self.as_resource_view().global_id()
    }

    /// Returns the "name" of the resource, e.g. the guest name for VMs/Containers or
    /// the hostname for nodes
    pub fn name(&self) -> &str {
        self.as_resource_view().name()
    }

    /// Returns the resource type, e.g. Node, Qemu, etc.
    pub fn resource_type(&self) -> ResourceType {
        self.as_resource_view().resource_type()
    }

    /// Returns the status of the resource, e.g. 'online' or 'offline'. The exact
    /// status values depends on the resource type.
    pub fn status(&self) -> &str {
        self.as_resource_view().status()
    }

    /// Returns additional properties of the resource. Only a PBS datastore
    /// returns values.
    pub fn properties(&self) -> String {
        self.as_resource_view().properties()
    }
}

#[api]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
/// Type of a PDM resource.
pub enum ResourceType {
    /// PVE Storage Resource
    #[serde(rename = "storage")]
    PveStorage,
    /// PVE Qemu Resource
    #[serde(rename = "qemu")]
    PveQemu,
    /// PVE LXC Resource
    #[serde(rename = "lxc")]
    PveLxc,
    /// PVE Network Resource
    #[serde(rename = "network")]
    PveNetwork,
    /// PBS Datastore Resource
    #[serde(rename = "datastore")]
    PbsDatastore,
    /// Node resource
    #[serde(rename = "node")]
    Node,
}

impl ResourceType {
    /// Returns a string representation of the type
    pub fn as_str(&self) -> &'static str {
        match self {
            ResourceType::PveStorage => "storage",
            ResourceType::PveQemu => "qemu",
            ResourceType::PveLxc => "lxc",
            ResourceType::PveNetwork => "network",
            ResourceType::PbsDatastore => "datastore",
            ResourceType::Node => "node",
        }
    }
}

impl std::fmt::Display for ResourceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl std::str::FromStr for ResourceType {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let resource_type = match s {
            "storage" => ResourceType::PveStorage,
            "qemu" => ResourceType::PveQemu,
            "lxc" => ResourceType::PveLxc,
            "network" => ResourceType::PveNetwork,
            "datastore" => ResourceType::PbsDatastore,
            "node" => ResourceType::Node,
            _ => bail!("invalid resource type"),
        };
        Ok(resource_type)
    }
}

#[api(
    "id-property": "id",
    "id-schema": {
        type: String,
        description: "Resource ID",
    },
)]
/// A PVE resource entry.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
#[serde(tag = "type")]
pub enum PveResource {
    /// Storage resource in PVE.
    Storage(PveStorageResource),
    /// QEMU guest resource in PVE.
    Qemu(PveQemuResource),
    /// LXC guest resource in PVE.
    Lxc(PveLxcResource),
    /// A PVE node.
    Node(PveNodeResource),
    /// Network in PVE.
    Network(PveNetworkResource),
}

/// A borrowed view of a resource that can come from a [Resource] or a [PveResource] This is useful
/// for having a single implementation of field access regardless of which of the types is used.
#[derive(Clone, Debug, PartialEq)]
pub enum ResourceView<'a> {
    /// Storage resource in PVE.
    PveStorage(&'a PveStorageResource),
    /// QEMU guest resource in PVE.
    PveQemu(&'a PveQemuResource),
    /// LXC guest resource in PVE.
    PveLxc(&'a PveLxcResource),
    /// A PVE node.
    PveNode(&'a PveNodeResource),
    /// Network in PVE.
    PveNetwork(&'a PveNetworkResource),
    /// A PBS node.
    PbsNode(&'a PbsNodeResource),
    /// Datastore on a PBS node.
    PbsDatastore(&'a PbsDatastoreResource),
}

impl<'a> ResourceView<'a> {
    /// Returns the local ID, not a globally unique one, e.g.
    /// `qemu/<vmid>`
    pub fn id(&self) -> String {
        match self {
            ResourceView::PveStorage(r) => format!("storage/{}/{}", r.node, r.storage),
            ResourceView::PveQemu(r) => format!("qemu/{}", r.vmid),
            ResourceView::PveLxc(r) => format!("lxc/{}", r.vmid),
            ResourceView::PveNode(r) => format!("node/{}", r.node),
            ResourceView::PveNetwork(r) => {
                if let PveNetworkResource::Zone(z) = r {
                    if z.legacy {
                        return format!("sdn/{}/{}", r.node(), r.name());
                    }
                }

                format!("network/{}/{}/{}", r.node(), r.network_type(), r.name())
            }
            ResourceView::PbsNode(r) => format!("node/{}", r.name),
            ResourceView::PbsDatastore(r) => r.name.clone(),
        }
    }

    /// Returns the PDM global ID for the resource, e.g.
    /// `remote/<remote-id>/guest/<vmid>`
    pub fn global_id(&self) -> &'a str {
        match self {
            ResourceView::PveStorage(r) => r.id.as_str(),
            ResourceView::PveQemu(r) => r.id.as_str(),
            ResourceView::PveLxc(r) => r.id.as_str(),
            ResourceView::PveNode(r) => r.id.as_str(),
            ResourceView::PveNetwork(r) => r.id(),
            ResourceView::PbsNode(r) => r.id.as_str(),
            ResourceView::PbsDatastore(r) => r.id.as_str(),
        }
    }

    /// Returns the "name" of the resource, e.g. the guest name for VMs/Containers or
    /// the hostname for nodes
    pub fn name(&self) -> &'a str {
        match self {
            ResourceView::PveStorage(r) => r.storage.as_str(),
            ResourceView::PveQemu(r) => r.name.as_str(),
            ResourceView::PveLxc(r) => r.name.as_str(),
            ResourceView::PveNode(r) => r.node.as_str(),
            ResourceView::PveNetwork(r) => r.name(),
            ResourceView::PbsNode(r) => r.name.as_str(),
            ResourceView::PbsDatastore(r) => r.name.as_str(),
        }
    }

    /// Returns the cluster node the resource is located on. Returns `None` if it's a PBS resource
    pub fn node(&self) -> Option<&'a str> {
        let node = match self {
            ResourceView::PveStorage(r) => &r.node,
            ResourceView::PveQemu(r) => &r.node,
            ResourceView::PveLxc(r) => &r.node,
            ResourceView::PveNode(r) => &r.node,
            ResourceView::PveNetwork(r) => r.node(),
            ResourceView::PbsNode(_) | ResourceView::PbsDatastore(_) => return None,
        };
        Some(node)
    }

    /// Returns the VMID if the resource has one. Returns `None` for non-guest resources.
    pub fn vmid(&self) -> Option<u32> {
        match self {
            ResourceView::PveQemu(qemu) => Some(qemu.vmid),
            ResourceView::PveLxc(lxc) => Some(lxc.vmid),
            _ => None,
        }
    }

    /// Returns the guest type if the resource has one. Returns `None` for non-guest resources.
    pub fn guest_type(&self) -> Option<GuestType> {
        match self {
            ResourceView::PveQemu(_) => Some(GuestType::Qemu),
            ResourceView::PveLxc(_) => Some(GuestType::Lxc),
            _ => None,
        }
    }

    /// Returns the tags of a guest. Returns an empty list for non-guest resources.
    pub fn tags(&self) -> &'a [String] {
        match self {
            ResourceView::PveQemu(qemu) => &qemu.tags,
            ResourceView::PveLxc(lxc) => &lxc.tags,
            _ => &[],
        }
    }

    /// Returns the pool of a guest. Returns `None` if the guest is in no pool or for non-guest
    /// resources.
    pub fn pool(&self) -> Option<&'a str> {
        let pool = match self {
            ResourceView::PveQemu(qemu) => &qemu.pool,
            ResourceView::PveLxc(lxc) => &lxc.pool,
            _ => return None,
        };
        (!pool.is_empty()).then_some(pool.as_str())
    }

    /// Returns the config lock of a guest. Returns `None` if the guest is not locked or for
    /// non-guest resources.
    pub fn lock(&self) -> Option<&'a str> {
        match self {
            ResourceView::PveQemu(qemu) => qemu.lock.as_deref(),
            ResourceView::PveLxc(lxc) => lxc.lock.as_deref(),
            _ => None,
        }
    }

    /// Returns the resource type, e.g. Node, Qemu, etc.
    pub fn resource_type(&self) -> ResourceType {
        match self {
            ResourceView::PveStorage(_) => ResourceType::PveStorage,
            ResourceView::PveQemu(_) => ResourceType::PveQemu,
            ResourceView::PveLxc(_) => ResourceType::PveLxc,
            ResourceView::PveNetwork(_) => ResourceType::PveNetwork,
            ResourceView::PveNode(_) | ResourceView::PbsNode(_) => ResourceType::Node,
            ResourceView::PbsDatastore(_) => ResourceType::PbsDatastore,
        }
    }

    /// Returns the status of the resource, e.g. 'online' or 'offline'. The exact
    /// status values depends on the resource type.
    pub fn status(&self) -> &'a str {
        match self {
            ResourceView::PveStorage(r) => r.status.as_str(),
            ResourceView::PveQemu(r) => r.status.as_str(),
            ResourceView::PveLxc(r) => r.status.as_str(),
            ResourceView::PveNode(r) => r.status.as_str(),
            ResourceView::PveNetwork(r) => r.status(),
            ResourceView::PbsNode(r) => {
                if r.uptime > 0 {
                    "online"
                } else {
                    "offline"
                }
            }
            ResourceView::PbsDatastore(r) => r.status().as_str(),
        }
    }

    /// Returns additional properties of the resource. Only a PBS datastore
    /// returns values.
    pub fn properties(&self) -> String {
        let mut properties = Vec::new();
        if let ResourceView::PbsDatastore(r) = self {
            if let Some(backend_type) = &r.backend_type {
                properties.push(backend_type.to_string());
            }
            if r.backing_device.is_some() {
                properties.push("removable".to_string());
            }
            if r.usable_usage() > PBS_DATASTORE_HIGH_USAGE_THRESHOLD {
                properties.push("high-usage".to_string());
            }
        }
        properties.join(",")
    }

    /// Returns whether the resource on the remote `remote` of type `remote_type` matches the value
    /// of a search term of the given category.
    pub fn matches_search(
        &self,
        remote: &str,
        remote_type: RemoteType,
        category: SearchCategory,
        value: &str,
    ) -> bool {
        match category {
            SearchCategory::Type => category.matches(self.resource_type().as_str(), value),
            SearchCategory::Name => category.matches(self.name(), value),
            SearchCategory::Id => category.matches(&self.id(), value),
            SearchCategory::Status => category.matches(self.status(), value),
            SearchCategory::Property => category.matches(&self.properties(), value),
            SearchCategory::Template => match self {
                ResourceView::PveQemu(PveQemuResource { template, .. })
                | ResourceView::PveLxc(PveLxcResource { template, .. }) => {
                    category.matches(&template.to_string(), value)
                }
                _ => false,
            },
            SearchCategory::Remote => category.matches(remote, value),
            SearchCategory::RemoteType => category.matches(&remote_type.to_string(), value),
            SearchCategory::NetworkType => match self {
                ResourceView::PveNetwork(network) => {
                    category.matches(network.network_type().as_str(), value)
                }
                _ => false,
            },
            SearchCategory::Node => self
                .node()
                .is_some_and(|node| category.matches(node, value)),
            SearchCategory::Tag => self.tags().iter().any(|tag| category.matches(tag, value)),
            SearchCategory::Pool => self
                .pool()
                .is_some_and(|pool| category.matches(pool, value)),
            SearchCategory::Lock => self
                .lock()
                .is_some_and(|lock| category.matches(lock, value)),
            SearchCategory::HaState => match self {
                ResourceView::PveQemu(PveQemuResource { ha_state, .. })
                | ResourceView::PveLxc(PveLxcResource { ha_state, .. }) => ha_state
                    .as_deref()
                    .is_some_and(|state| category.matches(state, value)),
                ResourceView::PveNode(PveNodeResource { ha_state, .. }) => ha_state
                    .as_ref()
                    .is_some_and(|state| category.matches(&state.to_string(), value)),
                _ => false,
            },
        }
    }
}

/// A category of the resource search, for search terms in the form `category:value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchCategory {
    Type,
    NetworkType,
    Name,
    Id,
    Status,
    Template,
    Remote,
    RemoteType,
    Property,
    Node,
    Tag,
    Pool,
    Lock,
    HaState,
}

impl std::str::FromStr for SearchCategory {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let category = match s.to_lowercase().as_str() {
            "type" => SearchCategory::Type,
            "network-type" => SearchCategory::NetworkType,
            "name" => SearchCategory::Name,
            "id" => SearchCategory::Id,
            "status" => SearchCategory::Status,
            "template" => SearchCategory::Template,
            "remote" => SearchCategory::Remote,
            "remote-type" => SearchCategory::RemoteType,
            "property" => SearchCategory::Property,
            "node" => SearchCategory::Node,
            "tag" => SearchCategory::Tag,
            "pool" => SearchCategory::Pool,
            "lock" => SearchCategory::Lock,
            "ha" => SearchCategory::HaState,
            _ => bail!("invalid category"),
        };
        Ok(category)
    }
}

impl SearchCategory {
    /// Returns whether `value`, the property of a resource or remote this category refers to,
    /// matches the value of a search term.
    pub fn matches(&self, value: &str, search_term: &str) -> bool {
        match self {
            SearchCategory::Type
            | SearchCategory::Status
            | SearchCategory::NetworkType
            | SearchCategory::Lock
            | SearchCategory::HaState => value
                .to_lowercase()
                .starts_with(&search_term.to_lowercase()),
            SearchCategory::Name
            | SearchCategory::Id
            | SearchCategory::Remote
            | SearchCategory::Node
            | SearchCategory::Tag
            | SearchCategory::Pool => value.to_lowercase().contains(&search_term.to_lowercase()),
            SearchCategory::Template => match (parse_boolean(value), parse_boolean(search_term)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            },
            SearchCategory::RemoteType => match (
                value.to_lowercase().parse::<RemoteType>(),
                search_term.to_lowercase().parse(),
            ) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            },
            SearchCategory::Property => value
                .to_lowercase()
                .split(",")
                .any(|property| property == search_term.to_lowercase()),
        }
    }
}

impl<'a> From<&'a Resource> for ResourceView<'a> {
    fn from(value: &'a Resource) -> Self {
        match value {
            Resource::PveStorage(r) => ResourceView::PveStorage(r),
            Resource::PveQemu(r) => ResourceView::PveQemu(r),
            Resource::PveLxc(r) => ResourceView::PveLxc(r),
            Resource::PveNode(r) => ResourceView::PveNode(r),
            Resource::PveNetwork(r) => ResourceView::PveNetwork(r),
            Resource::PbsNode(r) => ResourceView::PbsNode(r),
            Resource::PbsDatastore(r) => ResourceView::PbsDatastore(r),
        }
    }
}

impl<'a> From<&'a PveResource> for ResourceView<'a> {
    fn from(value: &'a PveResource) -> Self {
        match value {
            PveResource::Storage(r) => ResourceView::PveStorage(r),
            PveResource::Qemu(r) => ResourceView::PveQemu(r),
            PveResource::Lxc(r) => ResourceView::PveLxc(r),
            PveResource::Node(r) => ResourceView::PveNode(r),
            PveResource::Network(r) => ResourceView::PveNetwork(r),
        }
    }
}

/// A trait to that allows any struct which contains resources (e.g. PveStorageResource,
/// PveQemuResource, etc.) to be represented with a lifetime, so a reference. This makes it
/// possible to use a reference to such a resource in a generic manner.
pub trait AsResourceView {
    fn as_resource_view(&self) -> ResourceView<'_>;
}

impl<'a> AsResourceView for ResourceView<'a> {
    fn as_resource_view<'b>(&'b self) -> ResourceView<'a> {
        self.clone()
    }
}

impl AsResourceView for Resource {
    fn as_resource_view<'a>(&'a self) -> ResourceView<'a> {
        ResourceView::from(self)
    }
}

impl AsResourceView for &Resource {
    fn as_resource_view<'a>(&'a self) -> ResourceView<'a> {
        ResourceView::from(*self)
    }
}

impl AsResourceView for PveResource {
    fn as_resource_view<'a>(&'a self) -> ResourceView<'a> {
        ResourceView::from(self)
    }
}

impl AsResourceView for &PveResource {
    fn as_resource_view<'a>(&'a self) -> ResourceView<'a> {
        ResourceView::from(*self)
    }
}

#[api(
    properties: {
        tags: {
            type: Array,
            optional: true,
            items: {
                description: "A tag",
                type: String,
            }
        }
    }
)]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// QEMU VM resource on a PVE remote
pub struct PveQemuResource {
    /// Current CPU utilization
    pub cpu: f64,
    /// Maximum CPU utilization (Number of CPUs)
    pub maxcpu: f64,
    /// Root disk usage
    pub disk: u64,
    /// Root disk size
    pub maxdisk: u64,
    /// HA state, if the guest is managed by HA
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ha_state: Option<String>,
    /// Resource ID
    pub id: String,
    /// Config lock, if a task like a backup or migration holds one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    /// System memory
    pub maxmem: u64,
    /// Current memory usage
    pub mem: u64,
    /// Guest name
    pub name: String,
    /// Cluster node name
    pub node: String,
    /// Pool name
    pub pool: String,
    /// Current status
    pub status: String,
    /// Tags
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[serde(default)]
    pub tags: Vec<String>,
    /// Is template
    pub template: bool,
    /// Guest uptime
    pub uptime: u64,
    /// VMID
    pub vmid: u32,
}

#[api(
    properties: {
        tags: {
            type: Array,
            optional: true,
            items: {
                description: "A tag",
                type: String,
            }
        }
    }
)]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// LXC container resource on a PVE remote
pub struct PveLxcResource {
    /// Current CPU utilization
    pub cpu: f64,
    /// Maximum CPU utilization (Number of CPUs)
    pub maxcpu: f64,
    /// Root disk usage
    pub disk: u64,
    /// Root disk size
    pub maxdisk: u64,
    /// HA state, if the guest is managed by HA
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ha_state: Option<String>,
    /// Resource ID
    pub id: String,
    /// Config lock, if a task like a backup or migration holds one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    /// System memory
    pub maxmem: u64,
    /// Current memory usage
    pub mem: u64,
    /// Guest name
    pub name: String,
    /// Cluster node name
    pub node: String,
    /// Pool name
    pub pool: String,
    /// Current status
    pub status: String,
    /// Tags
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[serde(default)]
    pub tags: Vec<String>,
    /// Is template
    pub template: bool,
    /// Guest uptime
    pub uptime: u64,
    /// VMID
    pub vmid: u32,
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// HA State of a PVE node.
pub enum PveNodeHaState {
    /// The node is online and member of quorate partition
    Online,
    /// Node is a member of a quorate partition but in maintenance mode
    Maintenance,
    /// Not member of quorate partition, but possibly still running
    Unknown,
    /// Node needs to be fenced
    Fence,
    /// Node vanished from cluster member list
    Gone,
    /// Other (unknown) HA state
    #[serde(untagged)]
    Other(String),
}

serde_plain::derive_display_from_serialize!(PveNodeHaState);
serde_plain::derive_fromstr_from_deserialize!(PveNodeHaState);

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Node resource in a PVE cluster
pub struct PveNodeResource {
    /// CGroup Mode
    pub cgroup_mode: i64,
    /// Current CPU utilization
    pub cpu: f64,
    /// Maximum CPU utilization (Number of CPUs)
    pub maxcpu: f64,
    /// Resource ID
    pub id: String,
    /// System memory
    pub maxmem: u64,
    /// Current memory usage
    pub mem: u64,
    /// Cluster node name
    pub node: String,
    /// Node uptime
    pub uptime: u64,
    /// Node status
    pub status: String,
    /// Subscription level
    pub level: String,
    /// HA State
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ha_state: Option<PveNodeHaState>,
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Storage resource in a PVE remote
pub struct PveStorageResource {
    /// Storage usage
    pub disk: u64,
    /// Storage size
    pub maxdisk: u64,
    /// Resource ID
    pub id: String,
    /// Storage name
    pub storage: String,
    /// Cluster node name
    pub node: String,
    /// Storage status
    pub status: String,
    /// shared flag
    pub shared: bool,
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// SDN Zone
pub struct NetworkZoneResource {
    /// Resource ID
    pub id: String,
    /// Cluster node name
    pub node: String,
    /// Name of the resource
    pub network: String,
    /// SDN status (available / error)
    pub status: SdnStatus,
    /// Zone type
    pub zone_type: String,
    /// legacy
    pub legacy: bool,
}

impl NetworkZoneResource {
    pub fn status(&self) -> SdnStatus {
        self.status
    }
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// SDN Fabric
pub struct NetworkFabricResource {
    /// Resource ID
    pub id: String,
    /// Cluster node name
    pub node: String,
    /// Name of the resource
    pub network: String,
    /// SDN status (available / error)
    pub status: SdnStatus,
    /// faabric protocol
    pub protocol: String,
}

impl NetworkFabricResource {
    pub fn status(&self) -> SdnStatus {
        self.status
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Copy, Default)]
#[serde(rename_all = "lowercase")]
/// the status of SDN entities
///
/// On the PVE side we have Ok and Available, since SDN Zones have status available if they're ok, but the
/// localnetwork special zone has status ok. This enum merges both into the Available variant.
pub enum SdnStatus {
    Available,
    Error,
    Pending,
    #[serde(other)]
    #[default]
    Unknown,
}

impl std::str::FromStr for SdnStatus {
    type Err = Infallible;

    fn from_str(value: &str) -> Result<Self, Infallible> {
        Ok(match value {
            "ok" | "available" => Self::Available,
            "pending" => Self::Pending,
            "error" => Self::Error,
            _ => Self::Unknown,
        })
    }
}

proxmox_serde::forward_deserialize_to_from_str!(SdnStatus);
proxmox_serde::forward_display_to_serialize!(SdnStatus);

impl SdnStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Error => "error",
            Self::Pending => "pending",
            Self::Unknown => "unknown",
        }
    }
}

impl ApiType for SdnStatus {
    const API_SCHEMA: Schema = StringSchema::new("SDN status").schema();
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "network_type", rename_all = "lowercase")]
/// SDN resource in PDM
pub enum PveNetworkResource {
    Fabric(NetworkFabricResource),
    Zone(NetworkZoneResource),
}

impl ApiType for PveNetworkResource {
    const API_SCHEMA: Schema = OneOfSchema::new(
        "PVE Network resource",
        &(
            "network_type",
            false,
            &StringSchema::new("PVE Network resource type")
                .format(&ApiStringFormat::Enum(&[
                    EnumEntry::new("zone", "An SDN zone."),
                    EnumEntry::new("fabric", "An SDN fabric."),
                ]))
                .schema(),
        ),
        &[
            ("fabric", &NetworkFabricResource::API_SCHEMA),
            ("zone", &NetworkZoneResource::API_SCHEMA),
        ],
    )
    .schema();
}

impl PveNetworkResource {
    pub fn id(&self) -> &str {
        match self {
            Self::Zone(zone) => zone.id.as_str(),
            Self::Fabric(fabric) => fabric.id.as_str(),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Zone(zone) => zone.network.as_str(),
            Self::Fabric(fabric) => fabric.network.as_str(),
        }
    }

    pub fn node(&self) -> &str {
        match self {
            Self::Zone(zone) => zone.node.as_str(),
            Self::Fabric(fabric) => fabric.node.as_str(),
        }
    }

    pub fn status(&self) -> &str {
        match self {
            Self::Zone(zone) => zone.status.as_str(),
            Self::Fabric(fabric) => fabric.status.as_str(),
        }
    }

    pub fn network_type(&self) -> ClusterResourceNetworkType {
        match self {
            Self::Zone(_) => ClusterResourceNetworkType::Zone,
            Self::Fabric(_) => ClusterResourceNetworkType::Fabric,
        }
    }
}

#[api]
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// PBS node remote resource
pub struct PbsNodeResource {
    /// Current CPU utilization
    pub cpu: f64,
    /// Maximum CPU utilization (Number of CPUs)
    pub maxcpu: f64,
    /// Resource ID
    pub id: String,
    /// Current memory usage
    pub mem: u64,
    /// System memory
    pub maxmem: u64,
    /// Node name
    pub name: String,
    /// Uptime
    pub uptime: u64,
}

#[api]
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// PBS datastore resource
pub struct PbsDatastoreResource {
    /// Resource ID
    pub id: String,
    /// Total space
    pub maxdisk: u64,
    /// Use space
    pub disk: u64,
    /// Datastore name
    pub name: String,
    /// Datastore contents disk usage
    pub usage: f64,
    /// Datastore maintenance mode
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<String>,
    /// Datastore backing device
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backing_device: Option<String>,
    /// Datastore backend type
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_type: Option<String>,
    /// Space available to the Proxmox Backup Server. Can be less than the total minus the used
    /// space, for example if the file system reserves blocks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avail: Option<u64>,
    /// Mount status of a removable datastore
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_status: Option<DataStoreMountStatus>,
    /// Estimated time (UNIX epoch) when the datastore will be full. A time in the past means that
    /// the usage does not grow.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_full_date: Option<i64>,
    /// Summary of the last completed garbage collection
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gc_summary: Option<PbsDatastoreGcSummary>,
    /// The error that the Proxmox Backup Server reports for the datastore, for example if it
    /// cannot open it
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl PbsDatastoreResource {
    /// Returns the status of the datastore.
    pub fn status(&self) -> PbsDatastoreStatus {
        // A datastore in the "offline" maintenance mode cannot be opened, so the Proxmox Backup
        // Server reports an error for it as well.
        if self.maintenance.is_some() {
            PbsDatastoreStatus::UnderMaintenance
        } else if self.mount_status == Some(DataStoreMountStatus::NotMounted) {
            PbsDatastoreStatus::NotMounted
        } else if self.error.is_some() {
            PbsDatastoreStatus::Error
        } else {
            PbsDatastoreStatus::Online
        }
    }

    /// Returns the space of the datastore like the Proxmox Backup Server shows it, which leaves out
    /// space that the file system reserves, if the available space is known.
    pub fn usable_space(&self) -> u64 {
        match self.avail {
            Some(avail) => self.disk.saturating_add(avail),
            None => self.maxdisk,
        }
    }

    /// Returns the fraction of usable space that is used, falling back to [`Self::usage`] when the
    /// available space is unknown and returning `0.0` if usable space is `0`.
    pub fn usable_usage(&self) -> f64 {
        match self.avail {
            Some(_) => {
                let total = self.usable_space();
                if total > 0 {
                    self.disk as f64 / total as f64
                } else {
                    0.0
                }
            }
            None => self.usage,
        }
    }
}

#[api]
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Summary of the last completed garbage collection of a PBS datastore
pub struct PbsDatastoreGcSummary {
    /// Start time (UNIX epoch) of the last completed garbage collection, unset if none completed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run: Option<i64>,
    /// Bytes that the garbage collection removed
    pub removed_bytes: u64,
    /// Bytes pending removal, which are kept for safety
    pub pending_bytes: u64,
    /// Ratio of the data referenced by the backups to the data stored on disk
    pub deduplication_factor: f64,
    /// Number of chunks still marked as bad after the garbage collection
    pub bad_chunks: u64,
}

impl From<GarbageCollectionStatus> for PbsDatastoreGcSummary {
    fn from(status: GarbageCollectionStatus) -> Self {
        Self {
            last_run: status
                .upid
                .and_then(|upid| upid.parse::<UPID>().ok())
                .map(|upid| upid.starttime),
            removed_bytes: status.removed_bytes,
            pending_bytes: status.pending_bytes,
            deduplication_factor: match status.disk_bytes {
                0 => 1.0,
                disk_bytes => status.index_data_bytes as f64 / disk_bytes as f64,
            },
            bad_chunks: status.still_bad as u64,
        }
    }
}

/// The status of a Proxmox Backup Server datastore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PbsDatastoreStatus {
    /// The datastore is available.
    Online,
    /// The datastore is in a maintenance mode.
    UnderMaintenance,
    /// The datastore is removable and not mounted.
    NotMounted,
    /// The Proxmox Backup Server reports an error for the datastore.
    Error,
}

impl PbsDatastoreStatus {
    /// Returns the status as used in the `status` search category.
    pub fn as_str(&self) -> &'static str {
        match self {
            PbsDatastoreStatus::Online => "online",
            PbsDatastoreStatus::UnderMaintenance => "under-maintenance",
            PbsDatastoreStatus::NotMounted => "not-mounted",
            PbsDatastoreStatus::Error => "error",
        }
    }
}

#[api(
    properties: {
        remote: {
            schema: REMOTE_ID_SCHEMA,
        },
        resources: {
            type: Array,
            optional: true,
            items: {
                type: Resource,
            },
        }
     },
)]
#[derive(Clone, Debug, Serialize, Deserialize)]
/// Resource API response
pub struct RemoteResources {
    /// Remote name
    pub remote: String,

    /// Any error that occurred when querying remote resources
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,

    /// Array of resources found at this remote.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<Resource>,
}

#[api]
#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
/// Amount of guests in certain states
pub struct GuestStatusCount {
    /// Amount of running guests
    pub running: u64,
    /// Amount of stopped guests (excl. templates)
    pub stopped: u64,
    /// Amount of guests that are templates
    pub template: u64,
    /// Amount of guests with an unknown status
    pub unknown: u64,
}

#[api]
#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
/// Amount of nodes in certain states
pub struct NodeStatusCount {
    /// Amount of online nodes
    pub online: u64,
    /// Amount of offline nodes
    pub offline: u64,
    /// Amount of nodes with an unknown status
    pub unknown: u64,
}

#[api]
#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
/// Amount of storages in certain states
pub struct StorageStatusCount {
    /// Amount of available storages
    pub available: u64,
    /// Amount of storages with an unknown
    pub unknown: u64,
}

#[api]
#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
/// Amount of Proxmox Backup Server datastores with certain state
pub struct PbsDatastoreStatusCount {
    /// Amount of online datastores
    pub online: u64,
    /// Amount of datastores which are in a maintenance mode
    #[serde(skip_serializing_if = "Option::is_none")]
    pub under_maintenance: Option<u64>,
    /// Amount of datastores which have high datastore usage
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high_usage: Option<u64>,
    /// Amount of datastores in unknown state
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown: Option<u64>,
    /// Amount of removable datastores
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removable: Option<u64>,
    /// Amount of datastores with S3 backend
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s3_backend: Option<u64>,
    /// Amount of removable datastores that are not mounted
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_mounted: Option<u64>,
    /// Amount of datastores for which the Proxmox Backup Server reports an error
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<u64>,
}

#[api]
#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
/// Amount of SDN zones in certain states
pub struct SdnZoneCount {
    /// Amount of available / ok zones
    pub available: u64,
    /// Amount of sdn zones with pending changes
    pub pending: u64,
    /// Amount of erroneous sdn zones
    pub error: u64,
    /// Amount of sdn zones with an unknown status
    pub unknown: u64,
}

#[api]
#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
/// Statistics for CPU utilization
pub struct CpuStatistics {
    /// Number of utilized threads
    pub used: f64,
    /// Number of physically available cpu threads
    pub max: f64,
    /// Currently allocated cores of running guests (only on PVE)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allocated: Option<f64>,
}

#[api(
    properties: {
        "failed_remotes_list": {
            type: Array,
            optional: true,
            items: {
                type: FailedRemote,
            },
        },
        "remote-list": {
            type: Array,
            optional: true,
            items: {
                type: RemoteInfo,
            },
        }
    }
)]
#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
/// Describes the status of seen resources
pub struct ResourcesStatus {
    /// Amount of configured remotes
    pub remotes: u64,
    /// Amount of remotes that returned an error during querying
    pub failed_remotes: u64,
    /// Status of PVE nodes
    pub pve_nodes: NodeStatusCount,
    /// Status of QEMU Guests
    pub qemu: GuestStatusCount,
    /// Status of LXC Guests
    pub lxc: GuestStatusCount,
    /// Status of storage status
    pub storages: StorageStatusCount,
    /// Status of storage status
    pub sdn_zones: SdnZoneCount,
    /// Status of PBS Nodes
    pub pbs_nodes: NodeStatusCount,
    /// Status of PBS Datastores
    pub pbs_datastores: PbsDatastoreStatusCount,
    /// Combined CPU statistics for all PVE remotes
    pub pve_cpu_stats: CpuStatistics,
    /// Combined CPU statistics for all PBS remotes
    pub pbs_cpu_stats: CpuStatistics,
    /// Combined Memory statistics for all PVE remotes
    pub pve_memory_stats: MemoryStatus,
    /// Combined Memory statistics for all PBS remotes
    pub pbs_memory_stats: MemoryStatus,
    /// Combined Storage statistics for all PVE remotes (shared storages are only counted once per
    /// remote).
    pub pve_storage_stats: StorageStatus,
    /// Combined Storage statistics for all PBS remotes
    pub pbs_storage_stats: StorageStatus,
    /// List of the failed remotes including type and error
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_remotes_list: Vec<FailedRemote>,

    /// List of remote info
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[serde(rename = "remote-list")]
    pub remote_list: Vec<RemoteInfo>,
}

#[api]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
/// Basic remote status
pub enum RemoteStatus {
    /// Remote is healthy and reachable
    Good,
    /// Remote has at least one (non-fatal) issue
    Warning,
    /// Remote can't be reached or has a fatal error
    Error,
    #[default]
    /// Unknown status of a remote
    Unknown,
}

#[api(
    properties: {
        messages: {
            type: Array,
            optional: true,
            items: {
                description: "A warning or error message",
                type: String,
            },
        },
    },
)]
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
/// Basic information about a remote
pub struct RemoteInfo {
    /// The name of the remote
    pub name: String,
    /// The type of remote
    pub ty: RemoteType,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// The error or warning messages when the state is not good.
    pub messages: Vec<String>,
    /// The overall status of the remote
    pub status: RemoteStatus,
}

#[api]
#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
/// Error information for a failed remote
pub struct FailedRemote {
    /// Name of the failed remote
    pub name: String,
    /// Error that occurred when querying remote resources
    pub error: String,
    /// Type of the failed remote
    pub remote_type: RemoteType,
}

#[api(
    properties: {
        data: {
            type: Array,
            items: {
                type: f64,
                description: "An optional data point.",
            },
        }
    }
)]
#[derive(Default, Serialize, Deserialize, Clone, PartialEq)]
/// An RRD data series.
pub struct ResourceRrdData {
    /// The UNIX epoch of the first data point.
    pub start: u64,
    /// The resolution of the data points.
    pub resolution: u64,
    /// The data points.
    pub data: Vec<Option<f64>>,
}

#[api]
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// One entry for the list of "top entities"
pub struct TopEntity {
    /// The remote the resource is on
    pub remote: String,
    /// The resource information
    pub resource: Resource,
    /// The rrd data related to this entry.
    pub rrd_data: ResourceRrdData,
}

#[api(properties: { entries: { type: Array, items: { type: TopEntity } } })]
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Guests ranked by their latest complete byte-rate sample.
pub struct GuestIoRanking {
    pub ranking: crate::views::LeaderboardType,
    /// Visible running guests, excluding templates, without a recent complete sample.
    pub unavailable: u64,
    /// Ranked guests, highest rate last.
    pub entries: Vec<TopEntity>,
}

#[api(
    properties: {
        "guest-io": { type: Array, optional: true, items: { type: GuestIoRanking } },
        "guest-cpu": {
            type: Array,
            items: {
                type: TopEntity,
            },
        },
        "guest-memory": {
            type: Array,
            items: {
                type: TopEntity,
            },
            optional: true,
        },
        "node-cpu": {
            type: Array,
            items: {
                type: TopEntity,
            },
        },
        "node-memory": {
            type: Array,
            items: {
                type: TopEntity,
            },
        },
        "storage-usage": {
            type: Array,
            items: {
                type: TopEntity,
            },
            optional: true,
        },
    },
)]
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// The lists of the resources with the highest usage, in ascending order of their usage.
pub struct TopEntities {
    /// Selected guest byte-rate rankings, with one day of history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guest_io: Vec<GuestIoRanking>,
    /// The top entries for Guest CPU
    pub guest_cpu: Vec<TopEntity>,
    /// The top entries for Guest Memory
    // older versions do not return it
    #[serde(default)]
    pub guest_memory: Vec<TopEntity>,
    /// The top entries for Node CPU
    pub node_cpu: Vec<TopEntity>,
    /// The top entries for Node Memory
    pub node_memory: Vec<TopEntity>,
    /// The top entries for the usage of storages and datastores
    // older versions do not return it
    #[serde(default)]
    pub storage_usage: Vec<TopEntity>,
}

#[derive(PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuestType {
    Qemu,
    Lxc,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_guest(
        pool: &str,
        tags: &[&str],
        lock: Option<&str>,
        ha_state: Option<&str>,
    ) -> Resource {
        Resource::PveQemu(PveQemuResource {
            cpu: 0.0,
            maxcpu: 1.0,
            disk: 0,
            maxdisk: 0,
            ha_state: ha_state.map(String::from),
            id: "remote/remote/guest/100".into(),
            lock: lock.map(String::from),
            maxmem: 0,
            mem: 0,
            name: "vm".into(),
            node: "node1".into(),
            pool: pool.into(),
            status: "running".into(),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            template: false,
            uptime: 0,
            vmid: 100,
        })
    }

    fn matches(resource: &Resource, term: &str) -> bool {
        let (category, value) = term.split_once(':').unwrap();
        let category = category.parse().unwrap();
        resource
            .as_resource_view()
            .matches_search("remote", RemoteType::Pve, category, value)
    }

    #[test]
    fn search_guest_categories() {
        let guest = make_guest(
            "dev/team",
            &["prod", "web"],
            Some("backup"),
            Some("started"),
        );
        for (term, expected) in [
            ("node:node1", true),
            ("node:NODE", true),
            ("node:node2", false),
            ("tag:prod", true),
            ("tag:PRO", true),
            ("tag:eb", true),
            ("tag:db", false),
            ("pool:team", true),
            ("pool:dev/team", true),
            ("pool:qa", false),
            ("lock:back", true),
            ("lock:ackup", false),
            ("ha:start", true),
            ("ha:error", false),
        ] {
            assert_eq!(matches(&guest, term), expected, "{term}");
        }

        let guest = make_guest("", &[], None, None);
        for term in ["tag:a", "pool:a", "lock:a", "ha:a"] {
            assert!(!matches(&guest, term), "{term}");
        }
    }

    #[test]
    fn pbs_datastore_status() {
        let online = PbsDatastoreResource {
            id: "remote/remote/datastore/store".into(),
            name: "store".into(),
            ..Default::default()
        };
        assert_eq!(online.status(), PbsDatastoreStatus::Online);

        let error = PbsDatastoreResource {
            error: Some("unable to open chunk store".into()),
            ..online.clone()
        };
        assert_eq!(error.status(), PbsDatastoreStatus::Error);

        let not_mounted = PbsDatastoreResource {
            backing_device: Some("uuid".into()),
            mount_status: Some(DataStoreMountStatus::NotMounted),
            ..online.clone()
        };
        assert_eq!(not_mounted.status(), PbsDatastoreStatus::NotMounted);

        let offline = PbsDatastoreResource {
            maintenance: Some("offline".into()),
            error: Some("offline maintenance mode: ".into()),
            ..online.clone()
        };
        assert_eq!(offline.status(), PbsDatastoreStatus::UnderMaintenance);

        let error = Resource::PbsDatastore(error);
        assert!(matches(&error, "status:error"));
        assert!(!matches(&error, "status:online"));
        assert!(matches(
            &Resource::PbsDatastore(not_mounted),
            "status:not-mounted"
        ));

        let reserved_high = PbsDatastoreResource {
            maxdisk: 100,
            disk: 80,
            usage: 0.80,
            avail: Some(15),
            ..online
        };
        assert_eq!(reserved_high.usable_space(), 95);
        assert!(reserved_high.usable_usage() > PBS_DATASTORE_HIGH_USAGE_THRESHOLD);
        assert!(matches(
            &Resource::PbsDatastore(reserved_high),
            "property:high-usage"
        ));
    }

    #[test]
    fn search_node_categories() {
        let node = Resource::PveNode(PveNodeResource {
            cgroup_mode: 2,
            cpu: 0.0,
            maxcpu: 1.0,
            id: "remote/remote/node/node1".into(),
            maxmem: 0,
            mem: 0,
            node: "node1".into(),
            uptime: 0,
            status: "online".into(),
            level: String::new(),
            ha_state: Some(PveNodeHaState::Maintenance),
        });
        assert!(matches(&node, "node:node1"));
        assert!(matches(&node, "ha:maint"));
        assert!(!matches(&node, "pool:node1"));

        // resources of a Proxmox Backup Server have no node
        let datastore = Resource::PbsDatastore(PbsDatastoreResource {
            id: "remote/remote/datastore/store".into(),
            name: "store".into(),
            ..Default::default()
        });
        assert!(!matches(&datastore, "node:localhost"));
    }

    #[test]
    fn top_entities_without_new_lists() {
        let lists = serde_json::json!({ "guest-cpu": [], "node-cpu": [], "node-memory": [] });
        let lists: TopEntities = serde_json::from_value(lists).unwrap();
        assert!(lists.guest_memory.is_empty());
        assert!(lists.storage_usage.is_empty());
    }
}
