use serde::{Deserialize, Serialize};

/// What Dendrophylax last observed about an application's runtime.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RuntimeStatus {
    pub app_id: String,
    pub desired: String,
    /// `running`, `stopped`, `absent`, `failed`, `exited`, `building`, ...
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default)]
    pub restart_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Milliseconds since the epoch when this status was observed.
    #[serde(default)]
    pub observed_at: i64,
}

impl RuntimeStatus {
    pub fn new(app_id: &str, desired: &str, state: &str) -> Self {
        Self {
            app_id: app_id.to_string(),
            desired: desired.to_string(),
            state: state.to_string(),
            observed_at: crate::util::now_ms(),
            ..Self::default()
        }
    }

    pub fn failed(app_id: &str, desired: &str, error: impl Into<String>) -> Self {
        let mut status = Self::new(app_id, desired, "failed");
        status.error = Some(error.into());
        status
    }

    /// Whether Caddy should send traffic to this application.
    pub fn routable(&self) -> bool {
        self.state == "running" && self.health.as_deref() != Some("unhealthy")
    }
}

/// One deployment step recorded on a reconcile job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeploymentRecord {
    /// `deploy`, `replace`, `start`, `stop`, `remove`, `build`, `pull`, `noop`.
    pub action: String,
    /// `success` or `failed`.
    pub status: String,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_release_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_id: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: String,
    pub app_id: String,
    pub reason: String,
    /// The spec revision whose data this snapshot holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,
    pub size_bytes: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageInfo {
    pub app_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_path: Option<String>,
    pub host_path: String,
    pub data_bytes: i64,
    pub snapshot_bytes: i64,
    pub snapshot_retention: usize,
    pub snapshots: Vec<Snapshot>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CleanupReport {
    pub removed_containers: usize,
    pub removed_networks: usize,
    pub removed_images: usize,
    pub removed_snapshots: usize,
    pub removed_releases: usize,
    pub removed_revisions: usize,
    pub completed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DataReset {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    pub message: String,
}
