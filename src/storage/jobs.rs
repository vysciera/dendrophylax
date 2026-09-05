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
