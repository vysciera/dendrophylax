//! Applications and their spec revisions.

use std::collections::HashSet;

use serde::Serialize;
use turso::{Connection, Row};

use crate::{
    domain::spec::{ApplicationSpec, DesiredState, normalize_hostname},
    util::now_ms,
};

use super::{StorageError, Store, collect};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Application {
    pub id: String,
    pub current_revision: i64,
    pub spec: ApplicationSpec,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Revision {
    pub app_id: String,
    pub revision: i64,
    pub spec: ApplicationSpec,
    pub created_at: i64,
}

impl Store {
    /// Stores `spec` as the application's next revision and makes it current.
    /// Fails with a conflict when another application claims one of its domains.
    pub async fn save_spec(
        &self,
        app_id: String,
        spec: ApplicationSpec,
    ) -> Result<Revision, StorageError> {
        self.save_spec_if(app_id, spec, None).await
    }

    /// Like [`Store::save_spec`], but only when the application's current
    /// revision is `expected` (0 for an application that does not exist yet).
    /// Guards read-modify-write edits against lost updates.
    pub async fn save_spec_if(
        &self,
        app_id: String,
        spec: ApplicationSpec,
        expected: Option<i64>,
    ) -> Result<Revision, StorageError> {
        let encoded = serde_json::to_string(&spec)?;
        self.write(move |c| {
            Box::pin(async move {
                if let Some(expected) = expected {
                    let mut rows = c
                        .query("SELECT current_revision FROM applications WHERE id = ?1", [app_id.as_str()])
                        .await?;
                    let current: i64 = match rows.next().await? {
                        Some(row) => row.get(0)?,
                        None => 0,
                    };
                    drop(rows);
                    if current != expected {
                        return Err(StorageError::Precondition(format!(
                            "the spec changed: current revision is {current}, not {expected}"
                        )));
                    }
                }
                check_domains(c, &app_id, &spec).await?;

                let now = now_ms();
                let mut rows = c
                    .query(
                        "SELECT COALESCE(MAX(revision), 0) FROM spec_revisions WHERE app_id = ?1",
                        [app_id.as_str()],
                    )
                    .await?;
                let latest: i64 = match rows.next().await? {
                    Some(row) => row.get(0)?,
                    None => 0,
                };
                drop(rows);
                let revision = latest + 1;

                c.execute(
                    "INSERT INTO applications (id, current_revision, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?3) \
                     ON CONFLICT(id) DO UPDATE SET current_revision = ?2, updated_at = ?3",
                    turso::params![app_id.as_str(), revision, now],
                )
                .await?;
                c.execute(
                    "INSERT INTO spec_revisions (app_id, revision, spec, release_id, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    turso::params![app_id.as_str(), revision, encoded, spec.release.clone(), now],
                )
                .await?;

                Ok(Revision {
                    app_id,
                    revision,
                    spec,
                    created_at: now,
                })
            })
        })
        .await
    }

    /// Points the application back at an earlier, retained revision.
    pub async fn set_current_revision(
        &self,
        app_id: String,
        revision: i64,
    ) -> Result<Revision, StorageError> {
        self.write(move |c| {
            Box::pin(async move {
                let target = select_revision(c, &app_id, revision)
                    .await?
                    .ok_or_else(|| StorageError::NotFound(format!("revision {revision}")))?;
                check_domains(c, &app_id, &target.spec).await?;
                c.execute(
                    "UPDATE applications SET current_revision = ?1, updated_at = ?2 WHERE id = ?3",
                    turso::params![revision, now_ms(), app_id.as_str()],
                )
                .await?;
                Ok(target)
            })
        })
        .await
    }

    pub async fn get_application(&self, app_id: String) -> Result<Option<Application>, StorageError> {
        self.read(move |c| {
            Box::pin(async move {
                let rows = c
                    .query(
                        "SELECT a.id, a.current_revision, r.spec, a.created_at, a.updated_at \
                         FROM applications a JOIN spec_revisions r \
                         ON r.app_id = a.id AND r.revision = a.current_revision WHERE a.id = ?1",
                        [app_id.as_str()],
                    )
                    .await?;
                Ok(collect(rows, application_from_row).await?.pop())
            })
        })
        .await
    }

    pub async fn list_applications(&self) -> Result<Vec<Application>, StorageError> {
        self.read(|c| Box::pin(select_applications(c))).await
    }

    pub async fn list_revisions(&self, app_id: String) -> Result<Vec<Revision>, StorageError> {
        self.read(move |c| {
            Box::pin(async move {
                let rows = c
                    .query(
                        "SELECT app_id, revision, spec, created_at FROM spec_revisions \
                         WHERE app_id = ?1 ORDER BY revision DESC",
                        [app_id.as_str()],
                    )
                    .await?;
                collect(rows, revision_from_row).await
            })
        })
        .await
    }

    pub async fn get_revision(
        &self,
        app_id: String,
        revision: i64,
    ) -> Result<Option<Revision>, StorageError> {
        self.read(move |c| Box::pin(async move { select_revision(c, &app_id, revision).await }))
            .await
    }

    /// Deletes the oldest revisions of every application, keeping the newest
    /// `keep` and always the current one. Returns how many were removed.
    pub async fn prune_revisions(&self, keep: usize) -> Result<usize, StorageError> {
        let keep = keep.max(1) as i64;
        self.write(move |c| {
            Box::pin(async move {
                let removed = c
                    .execute(
                        "DELETE FROM spec_revisions WHERE rowid IN ( \
                           SELECT r.rowid FROM spec_revisions r JOIN applications a ON a.id = r.app_id \
                           WHERE r.revision <> a.current_revision \
                             AND r.revision <= (SELECT MAX(revision) FROM spec_revisions m \
                                                WHERE m.app_id = r.app_id) - ?1)",
                        [keep],
                    )
                    .await?;
                Ok(removed as usize)
            })
        })
        .await
    }

    /// Release ids referred to by any retained revision.
    pub async fn referenced_release_ids(&self) -> Result<HashSet<String>, StorageError> {
        self.read(|c| {
            Box::pin(async move {
                let rows = c
                    .query(
                        "SELECT DISTINCT release_id FROM spec_revisions WHERE release_id IS NOT NULL",
                        (),
                    )
                    .await?;
                Ok(collect(rows, |row| Ok(row.get::<String>(0)?))
                    .await?
                    .into_iter()
                    .collect())
            })
        })
        .await
    }
}

/// Refuses a spec whose enabled domains are already routed by another
/// application that is not absent.
async fn check_domains(c: &Connection, app_id: &str, spec: &ApplicationSpec) -> Result<(), StorageError> {
    if spec.desired == DesiredState::Absent {
        return Ok(());
    }
    if let Some(slug) = &spec.slug {
        for other in select_applications(c).await? {
            if other.id != app_id && other.spec.desired != DesiredState::Absent && other.spec.slug.as_ref() == Some(slug) {
                return Err(StorageError::Conflict(format!("slug {slug} is used by {}", other.id)));
            }
        }
    }
    let wanted: HashSet<String> = spec
        .domains
        .iter()
        .filter(|d| d.enabled)
        .map(|d| normalize_hostname(&d.hostname))
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    for other in select_applications(c).await? {
        if other.id == app_id || other.spec.desired == DesiredState::Absent {
            continue;
        }
        for domain in other.spec.domains.iter().filter(|d| d.enabled) {
            let host = normalize_hostname(&domain.hostname);
            if wanted.contains(&host) {
                return Err(StorageError::Conflict(format!(
                    "domain {host} is already routed to {}",
                    other.id
                )));
            }
        }
    }
    Ok(())
}

async fn select_applications(c: &Connection) -> Result<Vec<Application>, StorageError> {
    let rows = c
        .query(
            "SELECT a.id, a.current_revision, r.spec, a.created_at, a.updated_at \
             FROM applications a JOIN spec_revisions r \
             ON r.app_id = a.id AND r.revision = a.current_revision ORDER BY a.id",
            (),
        )
        .await?;
    collect(rows, application_from_row).await
}

async fn select_revision(
    c: &Connection,
    app_id: &str,
    revision: i64,
) -> Result<Option<Revision>, StorageError> {
    let rows = c
        .query(
            "SELECT app_id, revision, spec, created_at FROM spec_revisions \
             WHERE app_id = ?1 AND revision = ?2",
            turso::params![app_id, revision],
        )
        .await?;
    Ok(collect(rows, revision_from_row).await?.pop())
}

fn application_from_row(row: &Row) -> Result<Application, StorageError> {
    let spec: String = row.get(2)?;
    Ok(Application {
        id: row.get(0)?,
        current_revision: row.get(1)?,
        spec: serde_json::from_str(&spec)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

fn revision_from_row(row: &Row) -> Result<Revision, StorageError> {
    let spec: String = row.get(2)?;
    Ok(Revision {
        app_id: row.get(0)?,
        revision: row.get(1)?,
        spec: serde_json::from_str(&spec)?,
        created_at: row.get(3)?,
    })
}
