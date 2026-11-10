use std::collections::HashMap;
use std::fmt::{Debug, Display};
use std::str::FromStr;
use std::sync::OnceLock;

use anyhow::{Error, bail};
use const_format::concatcp;
use serde::{Deserialize, Serialize};

use proxmox_schema::{
    ApiStringFormat, ApiType, ArraySchema, Schema, StringSchema, Updater, api,
    api_types::SAFE_ID_REGEX_STR, const_regex,
};
use proxmox_section_config::{SectionConfig, SectionConfigPlugin, typed::ApiSectionDataEntry};

use crate::{
    PROXMOX_SAFE_ID_REGEX, SINGLE_LINE_COMMENT_SCHEMA, VIEW_ID_SCHEMA,
    pve::PVE_TAG_REGEX,
    remotes::{REMOTE_ID_SCHEMA, RemoteType},
    resource::{GuestType, ResourceType},
};

const_regex! {
    /// Regex for matching global resource IDs
    pub GLOBAL_RESOURCE_ID_REGEX = concatcp!(r"^", SAFE_ID_REGEX_STR, r"(\/", SAFE_ID_REGEX_STR, r")+$");

    /// Regex for the Proxmox VE resource pool names, which can be nested up to three levels.
    PVE_POOL_ID_REGEX = r"^[A-Za-z0-9.\-_]+(?:/[A-Za-z0-9.\-_]+){0,2}$";
}

/// Schema for filter rules.
pub const FILTER_RULE_SCHEMA: Schema = StringSchema::new("Filter rule for resources.")
    .format(&ApiStringFormat::VerifyFn(verify_filter_rule))
    .type_text(
        "[exact:]resource-type=<storage|qemu|lxc|network|datastore|node>\
            |[exact:]resource-pool=<pool-name>\
            |[exact:]tag=<tag-name>\
            |[exact:]remote=<remote-name>\
            |[exact:]resource-id=<resource-id>",
    )
    .schema();

/// Schema for list of filter rules.
pub const FILTER_RULE_LIST_SCHEMA: Schema =
    ArraySchema::new("List of filter rules.", &FILTER_RULE_SCHEMA).schema();

#[api(
    properties: {
        "id": {
            schema: VIEW_ID_SCHEMA,
        },
        "source-folder": {
            schema: crate::folders::FOLDER_PATH_SCHEMA,
            optional: true,
        },
        "include": {
            schema: FILTER_RULE_LIST_SCHEMA,
            optional: true,
        },
        "exclude": {
            schema: FILTER_RULE_LIST_SCHEMA,
            optional: true,
        },
        layout: {
            optional: true,
        },
        comment: {
            schema: SINGLE_LINE_COMMENT_SCHEMA,
            optional: true,
        },
    }
)]
#[derive(Clone, Debug, Default, Deserialize, Serialize, Updater, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// View definition
pub struct ViewConfig {
    /// View name.
    #[updater(skip)]
    pub id: String,

    /// Restrict the filters to remotes in this folder and its subfolders.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub source_folder: Option<String>,

    /// Include all resources by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub include_all: Option<bool>,

    /// List of includes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub include: Vec<FilterRule>,

    /// List of excludes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub exclude: Vec<FilterRule>,

    // we can't currently describe this with the 'api' macro so save
    // it simply as a string and check it in the add/update call
    /// The configured layout, encoded as json
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub layout: String,

    /// Comment describing the view.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[updater(serde(skip_serializing_if = "Option::is_none"))]
    pub comment: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
/// Enum for the different sections in the 'views.cfg' file.
pub enum ViewConfigEntry {
    // TODO: rename to just "View"?
    /// 'view' section
    View(ViewConfig),
}

const VIEW_SECTION_NAME: &str = "view";

impl ApiSectionDataEntry for ViewConfigEntry {
    fn section_config() -> &'static SectionConfig {
        static CONFIG: OnceLock<SectionConfig> = OnceLock::new();

        CONFIG.get_or_init(|| {
            let mut this = SectionConfig::new(&VIEW_ID_SCHEMA);

            this.register_plugin(SectionConfigPlugin::new(
                VIEW_SECTION_NAME.into(),
                Some("id".to_string()),
                ViewConfig::API_SCHEMA.unwrap_object_schema(),
            ));
            this
        })
    }

    fn section_type(&self) -> &'static str {
        match self {
            ViewConfigEntry::View(_) => VIEW_SECTION_NAME,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
/// Matcher for string-based values.
pub enum StringMatcher {
    Exact(String),
}

impl StringMatcher {
    /// Check if a given string matches.
    pub fn matches(&self, value: &str) -> bool {
        match self {
            StringMatcher::Exact(matched_value) => value == matched_value,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
/// Matcher for enum-based values.
pub struct EnumMatcher<T: PartialEq + Clone + Debug>(pub T);

impl<T: PartialEq + Debug + Clone> EnumMatcher<T> {
    /// Check if a given value matches.
    pub fn matches(&self, value: &T) -> bool {
        self.0 == *value
    }
}

#[derive(Clone, Debug, PartialEq)]
/// Filter rule for includes/excludes.
pub enum FilterRule {
    /// Match a resource type.
    ResourceType(EnumMatcher<ResourceType>),
    /// Match a resource pools (for PVE guests).
    ResourcePool(StringMatcher),
    /// Match a (global) resource ID, e.g. 'remote/<remote>/guest/<vmid>'.
    ResourceId(StringMatcher),
    /// Match a tag (for PVE guests).
    Tag(StringMatcher),
    /// Match a remote.
    Remote(StringMatcher),
}

impl FromStr for FilterRule {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some(s) = s.strip_prefix("exact:") {
            parse_filter_rule(s)
        } else {
            parse_filter_rule(s)
        }
    }
}

fn parse_filter_rule(s: &str) -> Result<FilterRule, Error> {
    Ok(match s.split_once('=') {
        Some(("resource-type", value)) => FilterRule::ResourceType(EnumMatcher(value.parse()?)),
        Some(("resource-pool", value)) => {
            if !PVE_POOL_ID_REGEX.is_match(value) {
                bail!("invalid resource-pool value: {value}");
            }

            let val = StringMatcher::Exact(value.into());
            FilterRule::ResourcePool(val)
        }
        Some(("resource-id", value)) => {
            if !GLOBAL_RESOURCE_ID_REGEX.is_match(value) {
                bail!("invalid resource-id value: {value}");
            }

            let val = StringMatcher::Exact(value.into());
            FilterRule::ResourceId(val)
        }
        Some(("tag", value)) => {
            if !PVE_TAG_REGEX.is_match(value) {
                bail!("invalid tag value: {value}");
            }
            let val = StringMatcher::Exact(value.into());
            FilterRule::Tag(val)
        }
        Some(("remote", value)) => {
            if !PROXMOX_SAFE_ID_REGEX.is_match(value) {
                let _ = REMOTE_ID_SCHEMA.parse_simple_value(value)?;
            }
            let val = StringMatcher::Exact(value.into());
            FilterRule::Remote(val)
        }
        Some((ty, _)) => bail!("invalid type: {ty}"),
        None => bail!("invalid filter rule: {s}"),
    })
}

// used for serializing below, caution!
impl Display for FilterRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FilterRule::ResourceType(EnumMatcher(resource_type)) => {
                write!(f, "exact:resource-type={resource_type}")
            }
            FilterRule::ResourceId(StringMatcher::Exact(value)) => {
                write!(f, "exact:resource-id={value}")
            }
            FilterRule::Tag(StringMatcher::Exact(value)) => write!(f, "exact:tag={value}"),
            FilterRule::Remote(StringMatcher::Exact(value)) => write!(f, "exact:remote={value}"),
            FilterRule::ResourcePool(StringMatcher::Exact(value)) => {
                write!(f, "exact:resource-pool={value}")
            }
        }
    }
}

proxmox_serde::forward_deserialize_to_from_str!(FilterRule);
proxmox_serde::forward_serialize_to_display!(FilterRule);

fn verify_filter_rule(input: &str) -> Result<(), anyhow::Error> {
    FilterRule::from_str(input).map(|_| ())
}

#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct ViewTemplate {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub layout: ViewLayout,
}

#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(rename_all = "kebab-case")]
#[serde(tag = "layout-type")]
pub enum ViewLayout {
    Rows {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rows: Vec<Vec<RowWidget>>,
    },
}

impl ViewLayout {
    /// Tests if this layout has unknown widget types
    pub fn has_unknown_widgets(&self) -> bool {
        match self {
            ViewLayout::Rows { rows } => {
                for row in rows {
                    for widget in row {
                        if let WidgetType::UnknownWidget { .. } = widget.r#type {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct RowWidget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flex: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(flatten)]
    pub r#type: WidgetType,
}

#[derive(Serialize, Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
/// A type of resource of a node
pub enum NodeResourceType {
    Cpu,
    Memory,
    Storage,
}

#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(rename_all = "kebab-case")]
#[serde(tag = "widget-type")]
pub enum WidgetType {
    #[serde(rename_all = "kebab-case")]
    Nodes {
        #[serde(skip_serializing_if = "Option::is_none")]
        remote_type: Option<RemoteType>,
    },
    #[serde(rename_all = "kebab-case")]
    Guests {
        #[serde(skip_serializing_if = "Option::is_none")]
        guest_type: Option<GuestType>,
    },
    NodeAttention,
    PbsDatastores,
    #[serde(rename_all = "kebab-case")]
    Remotes {
        show_wizard: bool,
    },
    Subscription,
    Sdn,
    #[serde(rename_all = "kebab-case")]
    Leaderboard {
        leaderboard_type: LeaderboardType,
        #[serde(default, skip_serializing_if = "LeaderboardGraphType::is_default")]
        graph_type: LeaderboardGraphType,
    },
    TaskList {
        mode: TaskListMode,
    },
    TaskSummary {
        grouping: TaskSummaryGrouping,
    },
    ResourceTree,
    #[serde(rename_all = "kebab-case")]
    /// Display node resources as gauge chart
    NodeResourceGauge {
        #[serde(skip_serializing_if = "Option::is_none")]
        resource: Option<NodeResourceType>,
        #[serde(skip_serializing_if = "Option::is_none")]
        remote_type: Option<RemoteType>,
    },
    /// A simple map
    Map,
    /// The update status of the remote nodes
    Updates,
    /// The health of the Ceph clusters
    Ceph,
    #[serde(untagged)]
    #[serde(rename_all = "kebab-case")]
    /// Catches all widgets for unknown types.
    /// This can happen for example if the frontend is not the same version as the backend.
    UnknownWidget {
        widget_type: String,
        #[serde(flatten)]
        extra: HashMap<String, serde_json::Value>,
    },
}

#[api]
#[derive(Serialize, Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
/// A list of the resources with the highest usage
pub enum LeaderboardType {
    /// Guests by CPU usage
    GuestCpu,
    /// Guests by memory usage
    GuestMemory,
    /// Guests by incoming network byte rate
    GuestNetIn,
    /// Guests by outgoing network byte rate
    GuestNetOut,
    /// Guests by disk read byte rate
    GuestDiskRead,
    /// Guests by disk write byte rate
    GuestDiskWrite,
    /// Nodes by CPU usage
    NodeCpu,
    /// Nodes by memory usage
    NodeMemory,
    /// Storages and datastores by usage
    StorageUsage,
}
serde_plain::derive_display_from_serialize!(LeaderboardType);

impl LeaderboardType {
    /// The lists calculated without a selection, matching older servers that do not support
    /// selecting lists. Clients showing only these lists omit the selection parameter; other lists
    /// are only calculated when selected.
    pub const DEFAULT_LISTS: &'static [Self] = &[Self::GuestCpu, Self::NodeCpu, Self::NodeMemory];
}

#[derive(Serialize, Deserialize, PartialEq, Clone, Copy, Default)]
#[serde(rename_all = "kebab-case")]
/// How the usage over time of an entity is drawn. Except for [`LeaderboardGraphType::Heatmap`],
/// the graphs are colored by height, so the colors match the ones of the heatmap for the same
/// usage.
pub enum LeaderboardGraphType {
    /// A bar colored by the usage at each point in time.
    #[default]
    Heatmap,
    /// A line showing the usage.
    Line,
    /// The filled area below the usage line.
    Area,
    /// Vertical bars showing the usage.
    Bar,
}

impl LeaderboardGraphType {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Serialize, Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
pub enum TaskSummaryGrouping {
    Category,
    Remote,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Hash, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
pub enum TaskListMode {
    Failed,
    Running,
    Migrations,
}

#[cfg(test)]
mod test {
    use anyhow::Error;

    use proxmox_section_config::typed::ApiSectionDataEntry;

    use super::*;

    fn parse_and_check_display(input: &str) -> Result<bool, Error> {
        let rule: FilterRule = input.parse()?;

        Ok(input == format!("{rule}"))
    }

    #[test]
    fn test_filter_rule() {
        assert!(parse_and_check_display("abc").is_err());
        assert!(parse_and_check_display("abc:").is_err());

        assert!(parse_and_check_display("resource-type:").is_err());
        assert!(parse_and_check_display("exact:resource-type=lxc").unwrap());
        assert!(parse_and_check_display("exact:resource-type=qemu").unwrap());
        assert!(parse_and_check_display("exact:resource-type=network").unwrap());
        assert!(parse_and_check_display("exact:resource-type=abc").is_err());

        assert!(parse_and_check_display("resource-pool:").is_err());
        assert!(parse_and_check_display("exact:resource-pool=somepool").unwrap());
        assert!(parse_and_check_display("exact:resource-pool=dev/team-a/web").unwrap());
        assert!(parse_and_check_display("exact:resource-pool=a/b/c/d").is_err());
        assert!(parse_and_check_display("exact:resource-pool=a//b").is_err());

        assert!(parse_and_check_display("resource-id:").is_err());
        assert!(parse_and_check_display("exact:resource-id=remote/someremote/guest/100").unwrap());
        assert!(parse_and_check_display("exact:resource-id=remote").is_err());

        assert!(parse_and_check_display("tag:").is_err());
        assert!(parse_and_check_display("exact:tag=sometag").unwrap());
        assert!(parse_and_check_display("exact:tag=C++").unwrap());
        assert!(parse_and_check_display("exact:tag=+tag").is_err());
        assert!(parse_and_check_display("exact:tag=some tag").is_err());

        assert!(parse_and_check_display("exact:remote=someremote").unwrap());
        assert!(parse_and_check_display("remote:a").is_err());
    }

    #[test]
    fn test_leaderboard_graph_type() -> Result<(), Error> {
        let widget = |graph_type| WidgetType::Leaderboard {
            leaderboard_type: LeaderboardType::GuestCpu,
            graph_type,
        };
        let minimal = r#"{"widget-type":"leaderboard","leaderboard-type":"guest-cpu"}"#;
        let explicit_heatmap = r#"{"widget-type":"leaderboard","leaderboard-type":"guest-cpu","graph-type":"heatmap"}"#;
        let bar =
            r#"{"widget-type":"leaderboard","leaderboard-type":"guest-cpu","graph-type":"bar"}"#;

        assert_eq!(
            serde_json::to_string(&widget(LeaderboardGraphType::Heatmap))?,
            minimal
        );
        assert_eq!(
            serde_json::to_string(&widget(LeaderboardGraphType::Bar))?,
            bar
        );
        assert!(
            serde_json::from_str::<WidgetType>(minimal)? == widget(LeaderboardGraphType::Heatmap)
        );
        assert!(
            serde_json::from_str::<WidgetType>(explicit_heatmap)?
                == widget(LeaderboardGraphType::Heatmap)
        );
        assert!(serde_json::from_str::<WidgetType>(bar)? == widget(LeaderboardGraphType::Bar));

        Ok(())
    }

    #[test]
    fn unknown_widgets_round_trip() {
        // a layout saved by a newer version, with a widget type and a leaderboard type unknown here
        let layout = serde_json::json!({
            "layout-type": "rows",
            "rows": [[
                { "widget-type": "sdn", "title": "Zones", "flex": 2.0 },
                { "widget-type": "future-widget", "title": "Future", "option": 1 },
                { "widget-type": "leaderboard", "leaderboard-type": "future-metric" },
            ]],
        });

        let parsed: ViewLayout = serde_json::from_value(layout.clone()).unwrap();
        let ViewLayout::Rows { rows } = &parsed;
        assert!(matches!(rows[0][0].r#type, WidgetType::Sdn));
        assert!(matches!(
            &rows[0][1].r#type,
            WidgetType::UnknownWidget { widget_type, .. } if widget_type == "future-widget"
        ));
        assert!(matches!(
            &rows[0][2].r#type,
            WidgetType::UnknownWidget { widget_type, .. } if widget_type == "leaderboard"
        ));
        assert!(parsed.has_unknown_widgets());

        // saving the layout again must keep what this version does not understand
        assert_eq!(serde_json::to_value(&parsed).unwrap(), layout);
    }

    #[test]
    fn known_widgets_round_trip() {
        let widgets = [
            serde_json::json!({ "widget-type": "updates", "title": "Updates" }),
            serde_json::json!({ "widget-type": "ceph" }),
            serde_json::json!({ "widget-type": "node-attention" }),
            serde_json::json!({ "widget-type": "task-list", "mode": "failed" }),
            serde_json::json!({ "widget-type": "task-list", "mode": "running" }),
            serde_json::json!({ "widget-type": "task-list", "mode": "migrations" }),
            serde_json::json!({ "widget-type": "leaderboard", "leaderboard-type": "guest-memory" }),
            serde_json::json!({ "widget-type": "leaderboard", "leaderboard-type": "storage-usage" }),
            serde_json::json!({ "widget-type": "leaderboard", "leaderboard-type": "guest-net-in" }),
            serde_json::json!({ "widget-type": "leaderboard", "leaderboard-type": "guest-net-out" }),
            serde_json::json!({ "widget-type": "leaderboard", "leaderboard-type": "guest-disk-read" }),
            serde_json::json!({ "widget-type": "leaderboard", "leaderboard-type": "guest-disk-write" }),
        ];
        for widget in widgets {
            let parsed: RowWidget = serde_json::from_value(widget.clone()).unwrap();
            assert!(
                !matches!(parsed.r#type, WidgetType::UnknownWidget { .. }),
                "{widget}"
            );
            assert_eq!(serde_json::to_value(&parsed).unwrap(), widget);
        }
    }

    #[test]
    fn config_smoke_test() {
        let config = "
view: some-view
    comment Some comment
    include-all true
    include exact:remote=someremote
    include remote=someremote
    include resource-type=qemu
    include exact:resource-type=qemu
    include resource-id=remote/someremote/guest/100
    include exact:resource-id=remote/someremote/guest/100
    include tag=sometag
    include exact:tag=sometag
    include resource-pool=somepool
    include exact:resource-pool=somepool
    exclude remote=someremote
    exclude exact:remote=someremote
    exclude resource-type=qemu
    exclude exact:resource-type=qemu
    exclude resource-id=remote/someremote/guest/100
    exclude exact:resource-id=remote/someremote/guest/100
    exclude tag=sometag
    exclude exact:tag=sometag
    exclude resource-pool=somepool
    exclude exact:resource-pool=somepool
";
        ViewConfigEntry::parse_section_config("views.cfg", config).unwrap();
    }
}
