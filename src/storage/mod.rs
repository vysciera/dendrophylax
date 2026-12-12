mod apps;
mod error;
mod jobs;
mod migrations;
mod releases;
mod secrets;
mod snapshots;

pub use apps::{Application, Revision};
pub use error::StorageError;
pub use jobs::{Enqueued, JobCounts};
pub use secrets::SecretInfo;

use std::{future::Future, path::Path, pin::Pin};

use crate::secretbox::SecretBox;

use tokio::sync::Mutex;
use turso::{Builder, Connection, Database, transaction::TransactionBehavior};

pub struct Store {
    _database: Database,
    connection: Mutex<Connection>,
    secret_box: Option<SecretBox>,
}

type TxFuture<'c, T> = Pin<Box<dyn Future<Output = Result<T, StorageError>> + Send + 'c>>;

impl Store {
    pub async fn memory() -> Result<Self, StorageError> {
        let database = Builder::new_local(":memory:").build().await?;

        Self::open(database).await
    }

    pub async fn local(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref();
        let database = Builder::new_local(&path.to_string_lossy()).build().await?;

        Self::open(database).await
    }

    async fn open(database: Database) -> Result<Self, StorageError> {
        let connection = database.connect()?;

        connection.execute("PRAGMA foreign_keys = ON", ()).await?;

        migrations::run(&connection).await?;

        Ok(Self {
            _database: database,
            connection: Mutex::new(connection),
            secret_box: None,
        })
    }

    /// Opens the database at `path` with secrets encrypted at rest. Secrets
    /// stored in plaintext are encrypted, and the file is then rewritten so the
    /// old values do not linger in freed pages. Returns how many were migrated.
    pub async fn local_encrypted(path: &Path, secret_box: SecretBox) -> Result<(Self, usize), StorageError> {
        let store = Self::local(path).await?.with_secret_box(secret_box.clone());
        let migrated = store.encrypt_stored_secrets().await?;
        if migrated == 0 {
            return Ok((store, 0));
        }
        let rewritten = path.with_extension("db.rewrite");
        let _ = std::fs::remove_file(&rewritten);
        store.backup_into(&rewritten).await?;
        drop(store);
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            let _ = std::fs::remove_file(format!("{}{suffix}", rewritten.display()));
        }
        std::fs::rename(&rewritten, path).map_err(|e| StorageError::Corrupt(format!("replace database: {e}")))?;
        Ok((Self::local(path).await?.with_secret_box(secret_box), migrated))
    }

    /// Encrypts secret values at rest from now on.
    pub fn with_secret_box(mut self, secret_box: SecretBox) -> Self {
        self.secret_box = Some(secret_box);
        self
    }

    pub(crate) fn secret_box(&self) -> Option<&SecretBox> {
        self.secret_box.as_ref()
    }

    /// Writes a consistent copy of the database to `target` (which must not exist).
    pub async fn backup_into(&self, target: &Path) -> Result<(), StorageError> {
        let target = target.to_string_lossy().replace('\'', "''");
        let connection = self.connection.lock().await;
        connection.execute(&format!("VACUUM INTO '{target}'"), ()).await?;
        Ok(())
    }


    /// Runs SQLite's integrity check; `Ok(())` when the database is sound.
    pub async fn integrity_check(&self) -> Result<(), StorageError> {
        let connection = self.connection.lock().await;
        let mut rows = connection.query("PRAGMA integrity_check", ()).await?;
        let result: String = match rows.next().await? {
            Some(row) => row.get(0)?,
            None => String::new(),
        };
        if result == "ok" {
            Ok(())
        } else {
            Err(StorageError::Corrupt(format!("integrity check failed: {result}")))
        }
    }

    pub async fn ping(&self) -> Result<(), StorageError> {
        let connection = self.connection.lock().await;

        let mut rows = connection.query("SELECT 1", ()).await?;

        rows.next().await?;

        Ok(())
    }

    /// Runs `body` inside an IMMEDIATE transaction: committed when it returns
    /// `Ok`, rolled back explicitly when it returns `Err`. (Dropping a turso
    /// transaction only rolls back lazily, on the connection's next use.)
    pub(crate) async fn write<T, F>(&self, body: F) -> Result<T, StorageError>
    where
        F: for<'c> FnOnce(&'c Connection) -> TxFuture<'c, T>,
    {
        let mut connection = self.connection.lock().await;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;

        match body(&transaction).await {
            Ok(value) => {
                transaction.commit().await?;
                Ok(value)
            }
            Err(error) => {
                transaction.rollback().await?;
                Err(error)
            }
        }
    }

    /// Runs `body` with the connection, outside any explicit transaction.
    pub(crate) async fn read<T, F>(&self, body: F) -> Result<T, StorageError>
    where
        F: for<'c> FnOnce(&'c Connection) -> TxFuture<'c, T>,
    {
        let connection = self.connection.lock().await;
        body(&connection).await
    }
}

/// Collects every row of a query through `map`.
pub(crate) async fn collect<T>(
    mut rows: turso::Rows,
    map: impl Fn(&turso::Row) -> Result<T, StorageError>,
) -> Result<Vec<T>, StorageError> {
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        out.push(map(&row)?);
    }
    Ok(out)
}
