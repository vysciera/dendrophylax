//! Application secrets. Values are written and read only by Dendrophylax;
//! the API lists names, never values.

use serde::Serialize;

use crate::util::now_ms;

use super::{StorageError, Store, collect};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SecretInfo {
    pub name: String,
    pub updated_at: i64,
}

impl Store {
    pub async fn set_secret(&self, app_id: String, name: String, value: String) -> Result<(), StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                c.execute(
                    "INSERT INTO secrets (app_id, name, value, updated_at) VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(app_id, name) DO UPDATE SET value = ?3, updated_at = ?4",
                    turso::params![app_id, name, value, now_ms()],
                )
                .await?;
                Ok(())
            })
        })
        .await
    }

    /// Returns whether a secret was removed.
    pub async fn delete_secret(&self, app_id: String, name: String) -> Result<bool, StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                let n = c
                    .execute(
                        "DELETE FROM secrets WHERE app_id = ?1 AND name = ?2",
                        turso::params![app_id, name],
                    )
                    .await?;
                Ok(n > 0)
            })
        })
        .await
    }

    pub async fn list_secrets(&self, app_id: String) -> Result<Vec<SecretInfo>, StorageError> {
        self.read(move |c| {
            Box::pin(async move {
                let rows = c
                    .query(
                        "SELECT name, updated_at FROM secrets WHERE app_id = ?1 ORDER BY name",
                        [app_id],
                    )
                    .await?;
                collect(rows, |row| {
                    Ok(SecretInfo {
                        name: row.get(0)?,
                        updated_at: row.get(1)?,
                    })
                })
                .await
            })
        })
        .await
    }

    /// Every secret value of an application, by name.
    pub async fn secret_values(&self, app_id: String) -> Result<Vec<(String, String)>, StorageError> {
        self.read(move |c| {
            Box::pin(async move {
                let rows = c
                    .query(
                        "SELECT name, value FROM secrets WHERE app_id = ?1 ORDER BY name",
                        [app_id],
                    )
                    .await?;
                collect(rows, |row| Ok((row.get(0)?, row.get(1)?))).await
            })
        })
        .await
    }
}


