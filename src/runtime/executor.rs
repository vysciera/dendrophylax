use std::{sync::Arc, time::Duration};

use crate::{
    domain::job::{Job, JobPayload, JobResult},
    worker::{ExecutionError, Executor, JobContext, Outcome},
};

use super::Runtime;

/// Runs jobs against the host runtime, each kind within its own time limit.
/// A job that hits its limit is abandoned where it is; the next reconcile
/// repairs any half-finished hand-off.
pub struct HostExecutor {
    runtime: Arc<Runtime>,
}

impl HostExecutor {
    pub fn new(runtime: Arc<Runtime>) -> Self {
        Self { runtime }
    }
}

fn limit(payload: &JobPayload) -> Duration {
    Duration::from_secs(match payload {
        JobPayload::Reconcile { .. } => 30 * 60,
        JobPayload::Restart { .. } => 2 * 60,
        JobPayload::Snapshot { .. } | JobPayload::Restore { .. } | JobPayload::ResetData { .. } => 10 * 60,
        JobPayload::Cleanup {} => 5 * 60,
    })
}

impl Executor for HostExecutor {
    async fn execute(&self, job: Job, ctx: JobContext) -> Result<Outcome, ExecutionError> {
        let runtime = &self.runtime;
        let timeout = limit(&job.payload);
        let work = async {
            match &job.payload {
                JobPayload::Reconcile { app_id, restore_snapshot, retry } => {
                    runtime.reconcile(app_id, restore_snapshot.as_deref(), *retry, &ctx).await
                }
                JobPayload::Restart { app_id } => {
                    let status = runtime.restart(app_id, &ctx).await?;
                    Ok(Outcome::message(format!("runtime restarted: {}", status.state)).with_result(JobResult {
                        runtime: Some(status),
                        ..JobResult::default()
                    }))
                }
                JobPayload::Snapshot { app_id, reason } => {
                    let snapshot = runtime.snapshot(app_id, reason, &ctx).await?;
                    Ok(Outcome::message(format!("snapshot {} created", snapshot.id)).with_result(JobResult {
                        snapshot: Some(snapshot),
                        ..JobResult::default()
                    }))
                }
                JobPayload::Restore { app_id, snapshot_id } => {
                    let snapshot = runtime.restore(app_id, snapshot_id, &ctx).await?;
                    Ok(Outcome::message(format!("snapshot {} restored", snapshot.id)).with_result(JobResult {
                        snapshot: Some(snapshot),
                        ..JobResult::default()
                    }))
                }
                JobPayload::ResetData { app_id, snapshot_first } => {
                    let reset = runtime.reset_data(app_id, *snapshot_first, &ctx).await?;
                    Ok(Outcome::message(reset.message.clone()).with_result(JobResult {
                        data_reset: Some(reset),
                        ..JobResult::default()
                    }))
                }
                JobPayload::Cleanup {} => {
                    let report = runtime.cleanup(&ctx).await?;
                    Ok(Outcome::message(format!(
                        "cleanup removed {} containers, {} networks, {} images, {} snapshots, {} releases, {} revisions",
                        report.removed_containers,
                        report.removed_networks,
                        report.removed_images,
                        report.removed_snapshots,
                        report.removed_releases,
                        report.removed_revisions
                    ))
                    .with_result(JobResult {
                        cleanup: Some(report),
                        ..JobResult::default()
                    }))
                }
            }
        };
        // Cancellation is cooperative: operations check for it between steps
        // (and builds stop at once), so a hand-off is never abandoned halfway.
        tokio::time::timeout(timeout, work)
            .await
            .unwrap_or_else(|_| Err(ExecutionError::new(format!("{} timed out after {timeout:?}", job.kind.as_str()))))
    }
}
