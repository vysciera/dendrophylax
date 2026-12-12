//! Application secrets. Values are written and read only by Dendrophylax;
//! the API lists names, never values.

use serde::Serialize;

use crate::{secretbox::SecretBox, util::now_ms};

use super::{StorageError, Store, collect};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SecretInfo {
    pub name: String,
    pub updated_at: i64,
}

impl Store {
    pub async fn set_secret(&self, app_id: String, name: String, value: String) -> Result<(), StorageError> {
        let value = match self.secret_box() {
            Some(secret_box) => secret_box.encrypt(&app_id, &name, &value).map_err(StorageError::Corrupt)?,
            None => value,
        };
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

    /// Every secret value of an application, by name, decrypted.
    pub async fn secret_values(&self, app_id: String) -> Result<Vec<(String, String)>, StorageError> {
        let stored: Vec<(String, String)> = self
            .read({
                let app_id = app_id.clone();
                move |c| {
                    Box::pin(async move {
                        let rows = c
                            .query(
                                "SELECT name, value FROM secrets WHERE app_id = ?1 ORDER BY name",
                                [app_id],
                            )
                            .await?;
                        collect(rows, |row| Ok((row.get(0)?, row.get(1)?))).await
                    })
                }
            })
            .await?;
        stored
            .into_iter()
            .map(|(name, value)| {
                if SecretBox::is_encrypted(&value) {
                    let secret_box = self
                        .secret_box()
                        .ok_or_else(|| StorageError::Corrupt("secrets are encrypted but no key is loaded".into()))?;
                    let plain = secret_box.decrypt(&app_id, &name, &value).map_err(StorageError::Corrupt)?;
                    Ok((name, plain))
                } else {
                    Ok((name, value))
                }
            })
            .collect()
    }

    /// Copies every secret of one application to another (re-encrypted for it).
    pub async fn copy_secrets(&self, from: String, to: String) -> Result<usize, StorageError> {
        let values = self.secret_values(from).await?;
        let count = values.len();
        for (name, value) in values {
            self.set_secret(to.clone(), name, value).await?;
        }
        Ok(count)
    }

    /// Encrypts any secrets stored before a key was configured. Returns how many.
    pub async fn encrypt_stored_secrets(&self) -> Result<usize, StorageError> {
        if self.secret_box().is_none() {
            return Ok(0);
        }
        let rows: Vec<(String, String, String)> = self
            .read(|c| {
                Box::pin(async move {
                    let rows = c.query("SELECT app_id, name, value FROM secrets", ()).await?;
                    collect(rows, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).await
                })
            })
            .await?;
        let mut migrated = 0;
        for (app_id, name, value) in rows {
            if !SecretBox::is_encrypted(&value) {
                self.set_secret(app_id, name, value).await?;
                migrated += 1;
            }
        }
        Ok(migrated)
    }
}


