//! Snapshot records. The archives themselves live on disk.

use turso::Row;

use crate::domain::status::Snapshot;

use super::{StorageError, Store, collect};

const COLUMNS: &str = "id, app_id, reason, revision, release_id, size_bytes, created_at";

impl Store {
    pub async fn insert_snapshot(&self, snapshot: Snapshot) -> Result<(), StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                c.execute(
                    &format!("INSERT INTO snapshots ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"),
                    turso::params![
                        snapshot.id,
                        snapshot.app_id,
                        snapshot.reason,
                        snapshot.revision,
                        snapshot.release_id,
                        snapshot.size_bytes,
                        snapshot.created_at,
                    ],
                )
                .await?;
                Ok(())
            })
        })
        .await
    }

    /// Newest first.
    pub async fn list_snapshots(&self, app_id: String) -> Result<Vec<Snapshot>, StorageError> {
        self.read(move |c| {
            Box::pin(async move {
                let rows = c
                    .query(
                        &format!("SELECT {COLUMNS} FROM snapshots WHERE app_id = ?1 ORDER BY id DESC"),
                        [app_id],
                    )
                    .await?;
                collect(rows, snapshot_from_row).await
            })
        })
        .await
    }

    pub async fn get_snapshot(&self, app_id: String, id: String) -> Result<Option<Snapshot>, StorageError> {
        self.read(move |c| {
            Box::pin(async move {
                let rows = c
                    .query(
                        &format!("SELECT {COLUMNS} FROM snapshots WHERE app_id = ?1 AND id = ?2"),
                        turso::params![app_id, id],
                    )
                    .await?;
                Ok(collect(rows, snapshot_from_row).await?.pop())
            })
        })
        .await
    }

    pub async fn delete_snapshot(&self, id: String) -> Result<(), StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                c.execute("DELETE FROM snapshots WHERE id = ?1", [id]).await?;
                Ok(())
            })
        })
        .await
    }
}

fn snapshot_from_row(row: &Row) -> Result<Snapshot, StorageError> {
    Ok(Snapshot {
        id: row.get(0)?,
        app_id: row.get(1)?,
        reason: row.get(2)?,
        revision: row.get(3)?,
        release_id: row.get(4)?,
        size_bytes: row.get(5)?,
        created_at: row.get(6)?,
    })
}
