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

use tokio::sync::Mutex;
use turso::{Builder, Connection, Database, transaction::TransactionBehavior};

pub struct Store {
    _database: Database,
    connection: Mutex<Connection>,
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
        })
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
