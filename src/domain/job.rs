use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::status::{CleanupReport, DataReset, DeploymentRecord, RuntimeStatus, Snapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Reconcile,
    Restart,
    Snapshot,
    Restore,
    ResetData,
    Cleanup,
}

impl JobKind {
    pub const ALL: [JobKind; 6] = [
        Self::Reconcile,
        Self::Restart,
        Self::Snapshot,
        Self::Restore,
        Self::ResetData,
        Self::Cleanup,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reconcile => "reconcile",
            Self::Restart => "restart",
            Self::Snapshot => "snapshot",
            Self::Restore => "restore",
            Self::ResetData => "reset_data",
            Self::Cleanup => "cleanup",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

/// What a job does, with a payload typed for its kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum JobPayload {
    /// Make the host match the application's current stored spec revision.
    Reconcile {
        app_id: String,
        /// Restore this snapshot (with the runtime stopped) before reconciling; set by rollback.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restore_snapshot: Option<String>,
        /// Deploy even a configuration whose last attempt failed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        retry: bool,
    },
    Restart {
        app_id: String,
    },
    Snapshot {
        app_id: String,
        #[serde(default)]
        reason: String,
    },
    Restore {
        app_id: String,
        snapshot_id: String,
    },
    ResetData {
        app_id: String,
        #[serde(default)]
        snapshot_first: bool,
    },
    Cleanup {},
}

impl JobPayload {
    pub fn kind(&self) -> JobKind {
        match self {
            Self::Reconcile { .. } => JobKind::Reconcile,
            Self::Restart { .. } => JobKind::Restart,
            Self::Snapshot { .. } => JobKind::Snapshot,
            Self::Restore { .. } => JobKind::Restore,
            Self::ResetData { .. } => JobKind::ResetData,
            Self::Cleanup {} => JobKind::Cleanup,
        }
    }

    /// The application this job is locked to; `None` for host-wide jobs.
    pub fn app_id(&self) -> Option<&str> {
        match self {
            Self::Reconcile { app_id, .. }
            | Self::Restart { app_id }
            | Self::Snapshot { app_id, .. }
            | Self::Restore { app_id, .. }
            | Self::ResetData { app_id, .. } => Some(app_id),
            Self::Cleanup {} => None,
        }
    }

    /// Heavy jobs (pulls, builds, data moves) share a small concurrency cap.
    pub fn heavy(&self) -> bool {
        matches!(
            self.kind(),
            JobKind::Reconcile | JobKind::Restore | JobKind::ResetData | JobKind::Cleanup
        )
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct JobResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<DeploymentRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup: Option<CleanupReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_reset: Option<DataReset>,
}

#[derive(Debug, Clone)]
pub struct NewJob {
    pub id: Uuid,
    pub payload: JobPayload,
}

impl NewJob {
    pub fn new(payload: JobPayload) -> Self {
        Self {
            // v7 identifiers sort by creation time, so ordering by id is FIFO.
            id: Uuid::now_v7(),
            payload,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Job {
    pub id: Uuid,
    pub kind: JobKind,
    pub app_id: Option<String>,
    pub status: JobStatus,
    pub payload: JobPayload,
    pub heavy: bool,
    pub stage: String,
    pub message: String,
    pub error: Option<String>,
    pub cancel_requested: bool,
    pub attempts: u32,
    pub result: Option<JobResult>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventLevel {
    Info,
    Error,
    Output,
}

impl EventLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Error => "error",
            Self::Output => "output",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "error" => Self::Error,
            "output" => Self::Output,
            _ => Self::Info,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobEvent {
    pub id: i64,
    pub job_id: Uuid,
    pub level: EventLevel,
    pub stage: String,
    pub message: String,
    pub created_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_round_trips_with_its_kind_tag() {
        let payload = JobPayload::ResetData {
            app_id: "app_0123456789abcdef01234567".into(),
            snapshot_first: true,
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["kind"], "reset_data");
        assert_eq!(serde_json::from_value::<JobPayload>(json).unwrap(), payload);
        assert_eq!(payload.kind().as_str(), "reset_data");
    }

    #[test]
    fn kinds_parse_back() {
        for kind in JobKind::ALL {
            assert_eq!(JobKind::parse(kind.as_str()), Some(kind));
        }
    }
}
