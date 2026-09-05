mod error;
mod jobs;
mod migrations;

pub use error::StorageError;

use tokio::sync::Mutex;
use turso::{Builder, Connection, Database};

pub struct Store {
    _database: Database,
    connection: Mutex<Connection>,
}

impl Store {
    pub async fn memory() -> Result<Self, StorageError> {
        let database = Builder::new_local(":memory:").build().await?;

        Self::open(database).await
    }

    pub async fn local(path: &str) -> Result<Self, StorageError> {
        let database = Builder::new_local(path).build().await?;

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
}
