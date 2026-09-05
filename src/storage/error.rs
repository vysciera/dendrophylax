use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("database error: {0}")]
    Database(#[from] turso::Error),

    #[error("invalid job id: {0}")]
    InvalidJobId(#[from] uuid::Error),

    #[error("invalid job kind: {0}")]
    InvalidJobKind(String),

    #[error("invalid job status: {0}")]
    InvalidJobStatus(String),

    #[error("invalid job payload: {0}")]
    InvalidPayload(#[from] serde_json::Error),

    #[error("invalid job attempt count: {0}")]
    InvalidAttempts(i64),

    #[error("job {0} disappeared after creation")]
    MissingCreatedJob(Uuid),

    #[error("job claim conflict for {0}")]
    ClaimConflict(String),
}
