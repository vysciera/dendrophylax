use thiserror::Error;
use uuid::Uuid;

use crate::domain::job::JobStatus;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("database error: {0}")]
    Database(#[from] turso::Error),

    #[error("invalid id: {0}")]
    InvalidId(#[from] uuid::Error),

    #[error("corrupt row: {0}")]
    Corrupt(String),

    #[error("invalid stored JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),

    #[error("job not found: {0}")]
    JobNotFound(Uuid),

    #[error("invalid job transition for {id}: {from:?} -> {to:?}")]
    InvalidTransition {
        id: Uuid,
        from: JobStatus,
        to: JobStatus,
    },

    /// A job could not be queued because another one holds its lock.
    #[error("{0}")]
    Conflict(String),

    #[error("{0} not found")]
    NotFound(String),

    /// The caller's expected revision is not the current one.
    #[error("{0}")]
    Precondition(String),
}
