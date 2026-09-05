use serde_json::Value;
use turso::{Row, transaction::TransactionBehavior};
use uuid::Uuid;

use crate::domain::job::{Job, JobKind, JobStatus, NewJob};

use super::{StorageError, Store};

impl Store {
    pub async fn create_job(&self, job: NewJob) -> Result<Job, StorageError> {
        let id = job.id;
        let payload = serde_json::to_string(&job.payload)?;

        {
            let connection = self.connection.lock().await;

            connection
                .execute(
                    r#"
                    INSERT INTO jobs (
                        id,
                        kind,
                        status,
                        payload
                    )
                    VALUES (?1, ?2, ?3, ?4)
                    "#,
                    turso::params![
                        id.to_string(),
                        job.kind.as_str(),
                        JobStatus::Queued.as_str(),
                        payload,
                    ],
                )
                .await?;
        }

        self.find_job(id)
            .await?
            .ok_or(StorageError::MissingCreatedJob(id))
    }

    pub async fn find_job(&self, id: Uuid) -> Result<Option<Job>, StorageError> {
        let connection = self.connection.lock().await;

        let mut rows = connection
            .query(
                r#"
                SELECT
                    id,
                    kind,
                    status,
                    payload,
                    attempts,
                    last_error,
                    created_at,
                    started_at,
                    finished_at
                FROM jobs
                WHERE id = ?1
                "#,
                [id.to_string()],
            )
            .await?;

        let Some(row) = rows.next().await? else {
            return Ok(None);
        };

        Ok(Some(job_from_row(&row)?))
    }

    pub async fn claim_next_job(&self) -> Result<Option<Job>, StorageError> {
        let mut connection = self.connection.lock().await;

        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;

        let mut rows = transaction
            .query(
                r#"
                SELECT id
                FROM jobs
                WHERE status = 'queued'
                ORDER BY created_at ASC, id ASC
                LIMIT 1
                "#,
                (),
            )
            .await?;

        let Some(row) = rows.next().await? else {
            drop(rows);
            transaction.commit().await?;

            return Ok(None);
        };

        let id: String = row.get(0)?;

        drop(rows);

        let changed = transaction
            .execute(
                r#"
                UPDATE jobs
                SET
                    status = 'running',
                    attempts = attempts + 1,
                    started_at = unixepoch(),
                    last_error = NULL
                WHERE id = ?1
                  AND status = 'queued'
                "#,
                [id.as_str()],
            )
            .await?;

        if changed != 1 {
            return Err(StorageError::ClaimConflict(id));
        }

        transaction
            .execute(
                r#"
                INSERT INTO job_events (
                    job_id,
                    event,
                    message
                )
                VALUES (
                    ?1,
                    'claimed',
                    'job claimed by worker'
                )
                "#,
                [id.as_str()],
            )
            .await?;

        let mut rows = transaction
            .query(
                r#"
                SELECT
                    id,
                    kind,
                    status,
                    payload,
                    attempts,
                    last_error,
                    created_at,
                    started_at,
                    finished_at
                FROM jobs
                WHERE id = ?1
                "#,
                [id.as_str()],
            )
            .await?;

        let row = rows
            .next()
            .await?
            .ok_or_else(|| StorageError::ClaimConflict(id.clone()))?;

        let job = job_from_row(&row)?;

        drop(rows);

        transaction.commit().await?;

        Ok(Some(job))
    }

    pub async fn succeed_job(&self, id: Uuid) -> Result<Job, StorageError> {
        self.finish_job(id, JobStatus::Succeeded, None).await
    }

    pub async fn fail_job(&self, id: Uuid, error: impl Into<String>) -> Result<Job, StorageError> {
        self.finish_job(id, JobStatus::Failed, Some(error.into()))
            .await
    }

    async fn finish_job(
        &self,
        id: Uuid,
        target: JobStatus,
        error: Option<String>,
    ) -> Result<Job, StorageError> {
        let mut connection = self.connection.lock().await;

        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;

        let mut rows = transaction
            .query(
                r#"
                SELECT status
                FROM jobs
                WHERE id = ?1
                "#,
                [id.to_string()],
            )
            .await?;

        let Some(row) = rows.next().await? else {
            drop(rows);

            return Err(StorageError::JobNotFound(id));
        };

        let raw_status: String = row.get(0)?;

        drop(rows);

        let current = JobStatus::parse(&raw_status)
            .ok_or_else(|| StorageError::InvalidJobStatus(raw_status))?;

        if current != JobStatus::Running {
            return Err(StorageError::InvalidTransition {
                id,
                from: current,
                to: target,
            });
        }

        let event = match target {
            JobStatus::Succeeded => "succeeded",
            JobStatus::Failed => "failed",

            _ => {
                return Err(StorageError::InvalidTransition {
                    id,
                    from: current,
                    to: target,
                });
            }
        };

        transaction
            .execute(
                r#"
                UPDATE jobs
                SET
                    status = ?1,
                    last_error = ?2,
                    finished_at = unixepoch()
                WHERE id = ?3
                  AND status = 'running'
                "#,
                turso::params![target.as_str(), error.as_deref(), id.to_string(),],
            )
            .await?;

        transaction
            .execute(
                r#"
                INSERT INTO job_events (
                    job_id,
                    event,
                    message
                )
                VALUES (?1, ?2, ?3)
                "#,
                turso::params![id.to_string(), event, error.as_deref(),],
            )
            .await?;

        let mut rows = transaction
            .query(
                r#"
                SELECT
                    id,
                    kind,
                    status,
                    payload,
                    attempts,
                    last_error,
                    created_at,
                    started_at,
                    finished_at
                FROM jobs
                WHERE id = ?1
                "#,
                [id.to_string()],
            )
            .await?;

        let row = rows.next().await?.ok_or(StorageError::JobNotFound(id))?;

        let job = job_from_row(&row)?;

        drop(rows);

        transaction.commit().await?;

        Ok(job)
    }
}

fn job_from_row(row: &Row) -> Result<Job, StorageError> {
    let id: String = row.get(0)?;
    let kind: String = row.get(1)?;
    let status: String = row.get(2)?;
    let payload: String = row.get(3)?;
    let attempts: i64 = row.get(4)?;

    let attempts = u32::try_from(attempts).map_err(|_| StorageError::InvalidAttempts(attempts))?;

    Ok(Job {
        id: Uuid::parse_str(&id)?,

        kind: JobKind::parse(&kind).ok_or_else(|| StorageError::InvalidJobKind(kind))?,

        status: JobStatus::parse(&status).ok_or_else(|| StorageError::InvalidJobStatus(status))?,

        payload: serde_json::from_str::<Value>(&payload)?,

        attempts,

        last_error: row.get(5)?,
        created_at: row.get(6)?,
        started_at: row.get(7)?,
        finished_at: row.get(8)?,
    })
}
