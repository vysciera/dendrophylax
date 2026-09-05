use turso::{Builder, Connection, Database};

pub struct Store {
    _database: Database,
    connection: Connection,
}

impl Store {
    pub async fn memory() -> turso::Result<Self> {
        let database = Builder::new_local(":memory:")
            .build()
            .await?;

        let connection = database.connect()?;

        Ok(Self {
            _database: database,
            connection,
        })
    }

    pub async fn local(path: &str) -> turso::Result<Self> {
        let database = Builder::new_local(path)
            .build()
            .await?;

        let connection = database.connect()?;

        Ok(Self {
            _database: database,
            connection,
        })
    }

    pub async fn ping(&self) -> turso::Result<()> {
        let mut rows = self
            .connection
            .query("SELECT 1", ())
            .await?;

        rows.next().await?;

        Ok(())
    }
}
