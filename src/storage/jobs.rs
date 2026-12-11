//! Durable jobs and their event history.
//!
//! Locking rules, checked when a job is queued and again when one is claimed:
//! - an application runs at most one job at a time, and its jobs run in the
//!   order they were queued;
//! - a host-wide job (cleanup) runs alone, and blocks every job queued after it;
//! - heavy jobs share a concurrency cap.
//!
//! Queueing a command (restart, snapshot, ...) is refused while the application
//! has any active job. A reconcile is never refused: it joins an already-queued
//! reconcile for the same application, or queues behind a running job, because
//! it always reads the latest stored spec when it runs.

use std::collections::{HashMap, HashSet};

use turso::{Connection, Row};
use uuid::Uuid;

use crate::{
    domain::job::{EventLevel, Job, JobEvent, JobKind, JobPayload, JobResult, JobStatus, NewJob},
    util::{now_ms, truncate},
};

use super::{StorageError, Store, collect};

const JOB_COLUMNS: &str = "id, kind, app_id, status, payload, heavy, stage, message, error, \
     cancel_requested, attempts, result, created_at, started_at, finished_at";

/// Maximum stored length of one event message.
const MAX_EVENT_BYTES: usize = 16 * 1024;

/// The outcome of queueing a job.
#[derive(Debug, Clone, PartialEq)]
pub struct Enqueued {
    pub job: Job,
    /// False when an identical queued reconcile already existed and was returned.
    pub created: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct JobCounts {
    pub running: i64,
    pub queued: i64,
}

impl Store {
    pub async fn enqueue_job(&self, job: NewJob) -> Result<Enqueued, StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                let app_id = job.payload.app_id().map(str::to_string);
                let kind = job.payload.kind();
                let active = active_jobs(c).await?;

                if let Some(app_id) = &app_id {
                    if kind == JobKind::Reconcile {
                        if let Some(existing) = active.iter().find(|a| {
                            a.status == JobStatus::Queued
                                && a.kind == JobKind::Reconcile
                                && a.app_id.as_deref() == Some(app_id)
                                && a.payload == job.payload
                        }) {
                            return Ok(Enqueued {
                                job: existing.clone(),
                                created: false,
                            });
                        }
                    } else if let Some(existing) =
                        active.iter().find(|a| a.app_id.as_deref() == Some(app_id))
                    {
                        return Err(StorageError::Conflict(format!(
                            "application {app_id} already has active job {}",
                            existing.id
                        )));
                    } else if let Some(global) = active.iter().find(|a| a.app_id.is_none()) {
                        return Err(StorageError::Conflict(format!(
                            "host-wide job {} is active",
                            global.id
                        )));
                    }
                } else if let Some(existing) = active.first() {
                    return Err(StorageError::Conflict(format!(
                        "another job ({}) is active",
                        existing.id
                    )));
                }

                let payload = serde_json::to_string(&job.payload)?;
                let created_at = now_ms();
                c.execute(
                    "INSERT INTO jobs (id, kind, app_id, status, payload, heavy, created_at) \
                     VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6)",
                    turso::params![
                        job.id.to_string(),
                        kind.as_str(),
                        app_id,
                        payload,
                        job.payload.heavy() as i64,
                        created_at,
                    ],
                )
                .await?;
                insert_event(c, job.id, EventLevel::Info, "queued", "queued").await?;

                let job = select_job(c, job.id)
                    .await?
                    .ok_or(StorageError::JobNotFound(job.id))?;
                Ok(Enqueued { job, created: true })
            })
        })
        .await
    }

    pub async fn find_job(&self, id: Uuid) -> Result<Option<Job>, StorageError> {
        self.read(move |c| Box::pin(select_job(c, id))).await
    }

    /// Lists jobs newest first, optionally for one application.
    pub async fn list_jobs(
        &self,
        app_id: Option<String>,
        limit: usize,
    ) -> Result<Vec<Job>, StorageError> {
        let limit = limit.clamp(1, 500) as i64;
        self.read(move |c| {
            Box::pin(async move {
                let rows = match app_id {
                    Some(app_id) => {
                        c.query(
                            &format!(
                                "SELECT {JOB_COLUMNS} FROM jobs WHERE app_id = ?1 ORDER BY id DESC LIMIT ?2"
                            ),
                            turso::params![app_id, limit],
                        )
                        .await?
                    }
                    None => {
                        c.query(
                            &format!("SELECT {JOB_COLUMNS} FROM jobs ORDER BY id DESC LIMIT ?1"),
                            [limit],
                        )
                        .await?
                    }
                };
                collect(rows, job_from_row).await
            })
        })
        .await
    }

    /// Claims the oldest job that the locking rules allow to start now.
    pub async fn claim_next_job(&self, heavy_cap: usize) -> Result<Option<Job>, StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                let active = active_jobs(c).await?;
                let Some(id) = pick_claimable(&active, heavy_cap) else {
                    return Ok(None);
                };

                let changed = c
                    .execute(
                        "UPDATE jobs SET status = 'running', attempts = attempts + 1, \
                         started_at = ?1, stage = 'starting', message = 'job started', error = NULL \
                         WHERE id = ?2 AND status = 'queued'",
                        turso::params![now_ms(), id.to_string()],
                    )
                    .await?;
                if changed != 1 {
                    return Err(StorageError::Conflict(format!("job {id} was claimed twice")));
                }
                insert_event(c, id, EventLevel::Info, "starting", "job started").await?;
                select_job(c, id).await
            })
        })
        .await
    }

    pub async fn update_job_stage(
        &self,
        id: Uuid,
        stage: String,
        message: String,
    ) -> Result<(), StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                c.execute(
                    "UPDATE jobs SET stage = ?1, message = ?2 WHERE id = ?3 AND status = 'running'",
                    turso::params![stage.as_str(), truncate(&message, 1024), id.to_string()],
                )
                .await?;
                insert_event(c, id, EventLevel::Info, &stage, &message).await
            })
        })
        .await
    }

    pub async fn add_job_event(
        &self,
        id: Uuid,
        level: EventLevel,
        stage: String,
        message: String,
    ) -> Result<(), StorageError> {
        self.write(move |c| Box::pin(async move { insert_event(c, id, level, &stage, &message).await }))
            .await
    }

    pub async fn set_job_result(&self, id: Uuid, result: JobResult) -> Result<(), StorageError> {
        let encoded = serde_json::to_string(&result)?;
        self.write(move |c| {
            Box::pin(async move {
                c.execute(
                    "UPDATE jobs SET result = ?1 WHERE id = ?2",
                    turso::params![encoded, id.to_string()],
                )
                .await?;
                Ok(())
            })
        })
        .await
    }

    pub async fn succeed_job(&self, id: Uuid, message: &str) -> Result<Job, StorageError> {
        self.finish_job(id, JobStatus::Succeeded, message.to_string(), None)
            .await
    }

    pub async fn fail_job(&self, id: Uuid, error: impl Into<String>) -> Result<Job, StorageError> {
        let error = error.into();
        self.finish_job(id, JobStatus::Failed, error.clone(), Some(error))
            .await
    }

    pub async fn cancel_running_job(&self, id: Uuid, message: &str) -> Result<Job, StorageError> {
        self.finish_job(id, JobStatus::Cancelled, message.to_string(), None)
            .await
    }

    /// Moves a running job to a final status. Only a running job can finish.
    pub async fn finish_job(
        &self,
        id: Uuid,
        target: JobStatus,
        message: String,
        error: Option<String>,
    ) -> Result<Job, StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                let current = select_job(c, id)
                    .await?
                    .ok_or(StorageError::JobNotFound(id))?;
                let allowed = current.status == JobStatus::Running
                    && matches!(
                        target,
                        JobStatus::Succeeded | JobStatus::Failed | JobStatus::Cancelled
                    );
                if !allowed {
                    return Err(StorageError::InvalidTransition {
                        id,
                        from: current.status,
                        to: target,
                    });
                }
                let stage = match target {
                    JobStatus::Succeeded => "complete",
                    other => other.as_str(),
                };
                c.execute(
                    "UPDATE jobs SET status = ?1, stage = ?2, message = ?3, error = ?4, finished_at = ?5 \
                     WHERE id = ?6 AND status = 'running'",
                    turso::params![
                        target.as_str(),
                        stage,
                        truncate(&message, 1024),
                        error.as_deref().map(|e| truncate(e, MAX_EVENT_BYTES)),
                        now_ms(),
                        id.to_string(),
                    ],
                )
                .await?;
                let level = if target == JobStatus::Failed {
                    EventLevel::Error
                } else {
                    EventLevel::Info
                };
                insert_event(c, id, level, stage, &message).await?;
                select_job(c, id).await?.ok_or(StorageError::JobNotFound(id))
            })
        })
        .await
    }

    /// Asks for a job to stop. A queued job is cancelled at once; a running one
    /// is flagged, and its worker sees the request. Returns the job as stored.
    pub async fn request_cancel(&self, id: Uuid) -> Result<Job, StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                let job = select_job(c, id)
                    .await?
                    .ok_or(StorageError::JobNotFound(id))?;
                match job.status {
                    JobStatus::Queued => {
                        c.execute(
                            "UPDATE jobs SET status = 'cancelled', stage = 'cancelled', \
                             message = 'cancelled before it started', cancel_requested = 1, \
                             finished_at = ?1 WHERE id = ?2",
                            turso::params![now_ms(), id.to_string()],
                        )
                        .await?;
                        insert_event(c, id, EventLevel::Info, "cancelled", "cancelled before it started")
                            .await?;
                    }
                    JobStatus::Running => {
                        c.execute(
                            "UPDATE jobs SET cancel_requested = 1 WHERE id = ?1",
                            [id.to_string()],
                        )
                        .await?;
                        insert_event(c, id, EventLevel::Info, "cancelling", "cancellation requested")
                            .await?;
                    }
                    _ => {
                        return Err(StorageError::Conflict(format!("job {id} is already finished")));
                    }
                }
                select_job(c, id).await?.ok_or(StorageError::JobNotFound(id))
            })
        })
        .await
    }

    pub async fn list_job_events(
        &self,
        id: Uuid,
        after: i64,
        limit: usize,
    ) -> Result<Vec<JobEvent>, StorageError> {
        let limit = limit.clamp(1, 1000) as i64;
        self.read(move |c| {
            Box::pin(async move {
                let rows = c
                    .query(
                        "SELECT id, job_id, level, stage, message, created_at FROM job_events \
                         WHERE job_id = ?1 AND id > ?2 ORDER BY id ASC LIMIT ?3",
                        turso::params![id.to_string(), after, limit],
                    )
                    .await?;
                collect(rows, |row| {
                    let job_id: String = row.get(1)?;
                    let level: String = row.get(2)?;
                    Ok(JobEvent {
                        id: row.get(0)?,
                        job_id: Uuid::parse_str(&job_id)?,
                        level: EventLevel::parse(&level),
                        stage: row.get(3)?,
                        message: row.get(4)?,
                        created_at: row.get(5)?,
                    })
                })
                .await
            })
        })
        .await
    }

    /// Marks jobs that were running when the daemon stopped as failed. Queued
    /// jobs stay queued and run normally.
    pub async fn recover_interrupted_jobs(&self) -> Result<usize, StorageError> {
        self.write(|c| {
            Box::pin(async move {
                let rows = c
                    .query("SELECT id FROM jobs WHERE status = 'running'", ())
                    .await?;
                let ids = collect(rows, |row| Ok(row.get::<String>(0)?)).await?;
                let message = "dendrophylax stopped before the job finished";
                for id in &ids {
                    c.execute(
                        "UPDATE jobs SET status = 'failed', stage = 'interrupted', message = ?1, \
                         error = ?1, finished_at = ?2 WHERE id = ?3",
                        turso::params![message, now_ms(), id.as_str()],
                    )
                    .await?;
                    insert_event(c, Uuid::parse_str(id)?, EventLevel::Error, "interrupted", message)
                        .await?;
                }
                Ok(ids.len())
            })
        })
        .await
    }

    /// Keeps the newest `keep_jobs` finished jobs, and at most `keep_events`
    /// events per job.
    pub async fn prune_jobs(&self, keep_jobs: usize, keep_events: usize) -> Result<(), StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                c.execute(
                    "DELETE FROM jobs WHERE id IN (SELECT id FROM jobs \
                     WHERE status NOT IN ('queued', 'running') ORDER BY id DESC LIMIT -1 OFFSET ?1)",
                    [keep_jobs as i64],
                )
                .await?;
                let rows = c
                    .query(
                        "SELECT job_id FROM job_events GROUP BY job_id HAVING COUNT(*) > ?1",
                        [keep_events as i64],
                    )
                    .await?;
                let over = collect(rows, |row| Ok(row.get::<String>(0)?)).await?;
                for job_id in over {
                    c.execute(
                        "DELETE FROM job_events WHERE job_id = ?1 AND id NOT IN \
                         (SELECT id FROM job_events WHERE job_id = ?1 ORDER BY id DESC LIMIT ?2)",
                        turso::params![job_id, keep_events as i64],
                    )
                    .await?;
                }
                Ok(())
            })
        })
        .await
    }

    pub async fn job_counts(&self) -> Result<JobCounts, StorageError> {
        self.read(|c| {
            Box::pin(async move {
                let mut rows = c
                    .query(
                        "SELECT \
                         COALESCE(SUM(CASE WHEN status = 'running' THEN 1 ELSE 0 END), 0), \
                         COALESCE(SUM(CASE WHEN status = 'queued' THEN 1 ELSE 0 END), 0) FROM jobs",
                        (),
                    )
                    .await?;
                let row = rows
                    .next()
                    .await?
                    .ok_or_else(|| StorageError::Corrupt("count returned no row".into()))?;
                Ok(JobCounts {
                    running: row.get(0)?,
                    queued: row.get(1)?,
                })
            })
        })
        .await
    }
}

/// Chooses which queued job may start, given every active job in id order.
fn pick_claimable(active: &[Job], heavy_cap: usize) -> Option<Uuid> {
    let running: Vec<&Job> = active
        .iter()
        .filter(|job| job.status == JobStatus::Running)
        .collect();
    if running.iter().any(|job| job.app_id.is_none()) {
        return None;
    }
    let busy_apps: HashSet<&str> = running.iter().filter_map(|job| job.app_id.as_deref()).collect();
    let running_heavy = running.iter().filter(|job| job.heavy).count();
    // Applications with an earlier job still waiting: later jobs for them must wait too.
    let mut waiting_apps: HashMap<&str, ()> = HashMap::new();

    for job in active.iter().filter(|job| job.status == JobStatus::Queued) {
        match job.app_id.as_deref() {
            None => {
                // A host-wide job runs alone and is a barrier for everything after it.
                return running.is_empty().then_some(job.id);
            }
            Some(app) => {
                let blocked = busy_apps.contains(app)
                    || waiting_apps.contains_key(app)
                    || (job.heavy && running_heavy >= heavy_cap.max(1));
                if !blocked {
                    return Some(job.id);
                }
                waiting_apps.insert(app, ());
            }
        }
    }
    None
}

async fn active_jobs(c: &Connection) -> Result<Vec<Job>, StorageError> {
    let rows = c
        .query(
            &format!(
                "SELECT {JOB_COLUMNS} FROM jobs WHERE status IN ('queued', 'running') ORDER BY id ASC"
            ),
            (),
        )
        .await?;
    collect(rows, job_from_row).await
}

async fn select_job(c: &Connection, id: Uuid) -> Result<Option<Job>, StorageError> {
    let mut rows = c
        .query(
            &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id = ?1"),
            [id.to_string()],
        )
        .await?;
    match rows.next().await? {
        Some(row) => Ok(Some(job_from_row(&row)?)),
        None => Ok(None),
    }
}

async fn insert_event(
    c: &Connection,
    id: Uuid,
    level: EventLevel,
    stage: &str,
    message: &str,
) -> Result<(), StorageError> {
    let message = message.trim();
    if message.is_empty() {
        return Ok(());
    }
    let stored = if message.len() > MAX_EVENT_BYTES {
        format!("{}\n... output truncated ...", truncate(message, MAX_EVENT_BYTES))
    } else {
        message.to_string()
    };
    c.execute(
        "INSERT INTO job_events (job_id, level, stage, message, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        turso::params![id.to_string(), level.as_str(), stage, stored, now_ms()],
    )
    .await?;
    Ok(())
}

fn job_from_row(row: &Row) -> Result<Job, StorageError> {
    let id: String = row.get(0)?;
    let kind: String = row.get(1)?;
    let status: String = row.get(3)?;
    let payload: String = row.get(4)?;
    let attempts: i64 = row.get(10)?;
    let result: Option<String> = row.get(11)?;

    let kind = JobKind::parse(&kind).ok_or_else(|| StorageError::Corrupt(format!("job kind {kind}")))?;
    let payload: JobPayload = serde_json::from_str(&payload)?;
    if payload.kind() != kind {
        return Err(StorageError::Corrupt(format!(
            "job {id} has kind {} but a {} payload",
            kind.as_str(),
            payload.kind().as_str()
        )));
    }

    Ok(Job {
        id: Uuid::parse_str(&id)?,
        kind,
        app_id: row.get(2)?,
        status: JobStatus::parse(&status)
            .ok_or_else(|| StorageError::Corrupt(format!("job status {status}")))?,
        payload,
        heavy: row.get::<i64>(5)? != 0,
        stage: row.get(6)?,
        message: row.get(7)?,
        error: row.get(8)?,
        cancel_requested: row.get::<i64>(9)? != 0,
        attempts: u32::try_from(attempts)
            .map_err(|_| StorageError::Corrupt(format!("attempts {attempts}")))?,
        result: result.map(|raw| serde_json::from_str(&raw)).transpose()?,
        created_at: row.get(12)?,
        started_at: row.get(13)?,
        finished_at: row.get(14)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(app: Option<&str>, status: JobStatus, heavy: bool) -> Job {
        let payload = match app {
            Some(app) => JobPayload::Restart { app_id: app.into() },
            None => JobPayload::Cleanup {},
        };
        Job {
            id: Uuid::now_v7(),
            kind: payload.kind(),
            app_id: app.map(str::to_string),
            status,
            payload,
            heavy,
            stage: String::new(),
            message: String::new(),
            error: None,
            cancel_requested: false,
            attempts: 0,
            result: None,
            created_at: 0,
            started_at: None,
            finished_at: None,
        }
    }

    #[test]
    fn one_job_per_application_in_order() {
        let a1 = job(Some("a"), JobStatus::Running, false);
        let a2 = job(Some("a"), JobStatus::Queued, false);
        let b1 = job(Some("b"), JobStatus::Queued, false);
        assert_eq!(pick_claimable(&[a1, a2, b1.clone()], 1), Some(b1.id));
    }

    #[test]
    fn later_jobs_for_a_waiting_application_wait_too() {
        let heavy = job(Some("a"), JobStatus::Queued, true);
        let light = job(Some("a"), JobStatus::Queued, false);
        let other = job(Some("b"), JobStatus::Running, true);
        // a's heavy job waits for the heavy cap, so a's light job must not overtake it.
        assert_eq!(pick_claimable(&[other, heavy, light], 1), None);
    }

    #[test]
    fn heavy_cap_applies() {
        let running = job(Some("a"), JobStatus::Running, true);
        let heavy = job(Some("b"), JobStatus::Queued, true);
        let light = job(Some("c"), JobStatus::Queued, false);
        assert_eq!(
            pick_claimable(&[running.clone(), heavy.clone(), light.clone()], 1),
            Some(light.id)
        );
        assert_eq!(pick_claimable(&[running, heavy.clone(), light], 2), Some(heavy.id));
    }

    #[test]
    fn host_wide_jobs_run_alone_and_block_later_jobs() {
        let running = job(Some("a"), JobStatus::Running, false);
        let global = job(None, JobStatus::Queued, true);
        let later = job(Some("b"), JobStatus::Queued, false);
        assert_eq!(pick_claimable(&[running, global.clone(), later.clone()], 2), None);
        assert_eq!(pick_claimable(&[global.clone(), later.clone()], 2), Some(global.id));

        let global_running = job(None, JobStatus::Running, true);
        assert_eq!(pick_claimable(&[global_running, later], 2), None);
    }
}
