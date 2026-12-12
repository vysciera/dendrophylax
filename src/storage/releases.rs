//! Release records, and the images Dendrophylax pulled or built.

use turso::Row;

use crate::{
    domain::release::{Release, ReleaseSource},
    util::now_ms,
};

use super::{StorageError, Store, collect};

const RELEASE_COLUMNS: &str = "id, app_id, kind, image, digest, version, sha256, size_bytes, created_at, notes";

impl Store {
    pub async fn insert_release(&self, release: Release) -> Result<(), StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                let (image, digest) = match &release.source {
                    ReleaseSource::Image { image, digest } => (Some(image.clone()), digest.clone()),
                    _ => (None, None),
                };
                c.execute(
                    &format!(
                        "INSERT INTO releases ({RELEASE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
                    ),
                    turso::params![
                        release.id.as_str(),
                        release.app_id.as_str(),
                        release.source.kind(),
                        image,
                        digest,
                        release.version.clone(),
                        release.sha256.clone(),
                        release.size_bytes,
                        release.created_at,
                        release.notes.clone(),
                    ],
                )
                .await?;
                Ok(())
            })
        })
        .await
    }

    pub async fn get_release(&self, id: String) -> Result<Option<Release>, StorageError> {
        self.read(move |c| {
            Box::pin(async move {
                let rows = c
                    .query(
                        &format!("SELECT {RELEASE_COLUMNS} FROM releases WHERE id = ?1"),
                        [id.as_str()],
                    )
                    .await?;
                Ok(collect(rows, release_from_row).await?.pop())
            })
        })
        .await
    }

    /// Lists releases newest first; for one application, or all of them.
    pub async fn list_releases(&self, app_id: Option<String>) -> Result<Vec<Release>, StorageError> {
        self.read(move |c| {
            Box::pin(async move {
                let rows = match app_id {
                    Some(app_id) => {
                        c.query(
                            &format!(
                                "SELECT {RELEASE_COLUMNS} FROM releases WHERE app_id = ?1 \
                                 ORDER BY created_at DESC"
                            ),
                            [app_id.as_str()],
                        )
                        .await?
                    }
                    None => {
                        c.query(
                            &format!("SELECT {RELEASE_COLUMNS} FROM releases ORDER BY created_at DESC"),
                            (),
                        )
                        .await?
                    }
                };
                collect(rows, release_from_row).await
            })
        })
        .await
    }

    pub async fn delete_release(&self, id: String) -> Result<(), StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                c.execute("DELETE FROM releases WHERE id = ?1", [id.as_str()])
                    .await?;
                Ok(())
            })
        })
        .await
    }

    pub async fn record_image(&self, reference: String, app_id: Option<String>) -> Result<(), StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                c.execute(
                    "INSERT INTO images (reference, app_id, recorded_at) VALUES (?1, ?2, ?3) \
                     ON CONFLICT(reference) DO UPDATE SET app_id = ?2, recorded_at = ?3",
                    turso::params![reference, app_id, now_ms()],
                )
                .await?;
                Ok(())
            })
        })
        .await
    }

    pub async fn list_images(&self) -> Result<Vec<String>, StorageError> {
        self.read(|c| {
            Box::pin(async move {
                let rows = c.query("SELECT reference FROM images ORDER BY reference", ()).await?;
                collect(rows, |row| Ok(row.get::<String>(0)?)).await
            })
        })
        .await
    }

    pub async fn forget_image(&self, reference: String) -> Result<(), StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                c.execute("DELETE FROM images WHERE reference = ?1", [reference])
                    .await?;
                Ok(())
            })
        })
        .await
    }
}

fn release_from_row(row: &Row) -> Result<Release, StorageError> {
    let kind: String = row.get(2)?;
    let image: Option<String> = row.get(3)?;
    let source = match kind.as_str() {
        "static" => ReleaseSource::Static,
        "source" => ReleaseSource::Source,
        "image" => ReleaseSource::Image {
            image: image.ok_or_else(|| StorageError::Corrupt("image release without image".into()))?,
            digest: row.get(4)?,
        },
        other => return Err(StorageError::Corrupt(format!("release kind {other}"))),
    };
    Ok(Release {
        id: row.get(0)?,
        app_id: row.get(1)?,
        source,
        version: row.get(5)?,
        sha256: row.get(6)?,
        size_bytes: row.get(7)?,
        created_at: row.get(8)?,
        notes: row.get(9)?,
    })
}
