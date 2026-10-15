use serde::{Deserialize, Serialize};

use proxmox_schema::{IntegerSchema, Schema, Updater, api};

use crate::{
    EMAIL_SCHEMA, HTTP_PROXY_SCHEMA, OPENSSL_CIPHERS_TLS_1_2_SCHEMA,
    OPENSSL_CIPHERS_TLS_1_3_SCHEMA, Translation,
};

/// Default number of days for which the history of remote tasks is kept.
pub const REMOTE_TASK_MAX_DAYS_DEFAULT: u32 = 7;

// The history is kept in one archive file per day, so a single day would be emptied at each
// rotation.
pub const REMOTE_TASK_MAX_DAYS_SCHEMA: Schema = IntegerSchema::new(
    "Number of days for which the history of remote tasks is kept, counting the current day. Days \
    start at 00:00 UTC.",
)
.minimum(2)
.maximum(365)
.default(REMOTE_TASK_MAX_DAYS_DEFAULT as i64)
.schema();

/// Default interval in seconds at which metrics are collected from the remotes.
pub const METRIC_COLLECTION_INTERVAL_DEFAULT: u64 = 600;

// Remotes keep about 30 minutes of metrics. The maximum leaves room for one missed scheduled
// collection, but longer delays can still leave gaps.
pub const METRIC_COLLECTION_INTERVAL_SCHEMA: Schema =
    IntegerSchema::new("Interval in seconds at which metrics are collected from the remotes.")
        .minimum(60)
        .maximum(900)
        .default(METRIC_COLLECTION_INTERVAL_DEFAULT as i64)
        .schema();

pub const TASK_LOG_MAX_DAYS_SCHEMA: Schema = IntegerSchema::new(
    "Retention period in days for the task archive of this host. Individual task logs may be kept \
    longer. Without it, the number of archive files is limited instead.",
)
.minimum(1)
.schema();

#[api(
    properties: {
       "http-proxy": {
            schema: HTTP_PROXY_SCHEMA,
            optional: true,
        },
        "email-from": {
            schema: EMAIL_SCHEMA,
            optional: true,
        },
        "ciphers-tls-1.3": {
            schema: OPENSSL_CIPHERS_TLS_1_3_SCHEMA,
            optional: true,
        },
        "ciphers-tls-1.2": {
            schema: OPENSSL_CIPHERS_TLS_1_2_SCHEMA,
            optional: true,
        },
        "default-lang" : {
            schema: Translation::API_SCHEMA,
            optional: true,
        },
        "remote-task-max-days": {
            schema: REMOTE_TASK_MAX_DAYS_SCHEMA,
            optional: true,
        },
        "metric-collection-interval": {
            schema: METRIC_COLLECTION_INTERVAL_SCHEMA,
            optional: true,
        },
        "task-log-max-days": {
            schema: TASK_LOG_MAX_DAYS_SCHEMA,
            optional: true,
        },
    },
)]
#[derive(Deserialize, Serialize, Updater)]
#[serde(rename_all = "kebab-case")]
/// Node specific configuration.
pub struct NodeConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_proxy: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_from: Option<String>,

    /// List of TLS ciphers for TLS 1.3 that will be used by the proxy. (Proxy has to be restarted for changes to take effect)
    #[serde(skip_serializing_if = "Option::is_none", rename = "ciphers-tls-1.3")]
    pub ciphers_tls_1_3: Option<String>,

    /// List of TLS ciphers for TLS <= 1.2 that will be used by the proxy. (Proxy has to be restarted for changes to take effect)
    #[serde(skip_serializing_if = "Option::is_none", rename = "ciphers-tls-1.2")]
    pub ciphers_tls_1_2: Option<String>,

    /// Default language used in the GUI
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_lang: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_task_max_days: Option<u32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub metric_collection_interval: Option<u64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_log_max_days: Option<usize>,
}

impl NodeConfig {
    /// Number of days for which the history of remote tasks is kept, counting the current day.
    pub fn remote_task_max_days(&self) -> u32 {
        self.remote_task_max_days
            .unwrap_or(REMOTE_TASK_MAX_DAYS_DEFAULT)
    }

    /// Interval in seconds at which metrics are collected from the remotes.
    pub fn metric_collection_interval(&self) -> u64 {
        self.metric_collection_interval
            .unwrap_or(METRIC_COLLECTION_INTERVAL_DEFAULT)
    }
}
