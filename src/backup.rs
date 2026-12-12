//! Database backups: a consistent copy (`VACUUM INTO`) checked by SQLite's
//! integrity check, with a SHA-256 manifest. Restoring is offline only.
//! The secret key is deliberately not included; back it up separately.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    storage::Store,
    util::{now_ms, sha256::file_hex},
};

const DATABASE: &str = "dendrophylax.db";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub created_at: i64,
    /// File name -> SHA-256.
    pub files: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BackupInfo {
    pub name: String,
    pub path: String,
    pub size_bytes: u64,
    pub created_at: i64,
}

/// `2026-12-11T09:05:03Z`-style UTC stamp from milliseconds (for names).
pub fn utc_stamp(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Takes a backup into `root/dendrophylax-<stamp>/` and keeps the newest `retention`.
pub async fn create(store: &Store, root: &Path, retention: usize) -> Result<BackupInfo, String> {
    store.integrity_check().await.map_err(|e| e.to_string())?;
    fs::create_dir_all(root).map_err(|e| format!("create {}: {e}", root.display()))?;
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    let created_at = now_ms();
    let mut name = format!("dendrophylax-{}", utc_stamp(created_at));
    if root.join(&name).exists() {
        name = format!("{name}-{}", &crate::util::token24()[..6]);
    }
    let staged = root.join(format!(".{name}.partial"));
    let result = async {
        fs::create_dir(&staged).map_err(|e| e.to_string())?;
        let database = staged.join(DATABASE);
        store.backup_into(&database).await.map_err(|e| e.to_string())?;
        let _ = fs::remove_file(staged.join(format!("{DATABASE}-wal")));
        fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
        let manifest = Manifest {
            version: 1,
            created_at,
            files: [(DATABASE.to_string(), file_hex(&database).map_err(|e| e.to_string())?)].into(),
        };
        let encoded = serde_json::to_vec_pretty(&manifest).expect("manifest serializes");
        fs::write(staged.join("manifest.json"), encoded).map_err(|e| e.to_string())?;
        fs::rename(&staged, root.join(&name)).map_err(|e| e.to_string())
    }
    .await;
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&staged);
        return Err(format!("backup failed: {error}"));
    }
    prune(root, retention);
    let path = root.join(&name);
    Ok(BackupInfo {
        size_bytes: fs::metadata(path.join(DATABASE)).map(|m| m.len()).unwrap_or(0),
        path: path.display().to_string(),
        name,
        created_at,
    })
}

pub fn list(root: &Path) -> Vec<BackupInfo> {
    let mut items: Vec<BackupInfo> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("dendrophylax-"))
        .filter_map(|e| {
            let manifest: Manifest = serde_json::from_slice(&fs::read(e.path().join("manifest.json")).ok()?).ok()?;
            Some(BackupInfo {
                name: e.file_name().to_string_lossy().into_owned(),
                path: e.path().display().to_string(),
                size_bytes: fs::metadata(e.path().join(DATABASE)).map(|m| m.len()).unwrap_or(0),
                created_at: manifest.created_at,
            })
        })
        .collect();
    items.sort_by_key(|b| std::cmp::Reverse(b.created_at));
    items
}

fn prune(root: &Path, retention: usize) {
    for old in list(root).into_iter().skip(retention.max(1)) {
        let _ = fs::remove_dir_all(old.path);
    }
}

/// Checks every file of a backup against its manifest.
pub fn verify(backup: &Path) -> Result<Manifest, String> {
    let raw = fs::read(backup.join("manifest.json")).map_err(|e| format!("read manifest: {e}"))?;
    let manifest: Manifest = serde_json::from_slice(&raw).map_err(|e| format!("bad manifest: {e}"))?;
    if manifest.version != 1 {
        return Err("unsupported backup manifest version".into());
    }
    if !manifest.files.contains_key(DATABASE) {
        return Err("backup has no database".into());
    }
    for (name, expected) in &manifest.files {
        if name.contains('/') || name.starts_with('.') {
            return Err(format!("unsafe file name {name:?} in manifest"));
        }
        let actual = file_hex(&backup.join(name)).map_err(|e| format!("read {name}: {e}"))?;
        if &actual != expected {
            return Err(format!("checksum mismatch for {name}"));
        }
    }
    Ok(manifest)
}

/// Replaces the database at `database` with the backup's. The daemon must be stopped.
pub fn restore(backup: &Path, database: &Path) -> Result<PathBuf, String> {
    verify(backup)?;
    let temporary = database.with_extension("db.restore");
    fs::copy(backup.join(DATABASE), &temporary).map_err(|e| format!("copy: {e}"))?;
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    for suffix in ["-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{suffix}", database.display()));
    }
    fs::rename(&temporary, database).map_err(|e| format!("replace database: {e}"))?;
    Ok(database.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::job::{JobPayload, NewJob};

    #[test]
    fn stamps() {
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        assert_eq!(utc_stamp(1_765_444_503_000), "20251211T091503Z");
        assert_eq!(utc_stamp(951_782_400_000), "20000229T000000Z");
    }

    #[tokio::test]
    async fn backup_verify_restore_and_prune() {
        let dir = std::env::temp_dir().join(format!("dph-backup-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dendrophylax.db");
        let store = Store::local(&path).await.unwrap();
        let job = store
            .enqueue_job(NewJob::new(JobPayload::Restart { app_id: "app_aaaaaaaaaaaaaaaaaaaaaaaa".into() }))
            .await
            .unwrap()
            .job;
        let root = dir.join("backups");
        let first = create(&store, &root, 2).await.unwrap();
        verify(Path::new(&first.path)).unwrap();
        for _ in 0..2 {
            create(&store, &root, 2).await.unwrap();
        }
        assert_eq!(list(&root).len(), 2);

        // Tampering is caught.
        let newest = PathBuf::from(&list(&root)[0].path);
        let copy = dir.join("tampered");
        fs::create_dir_all(&copy).unwrap();
        fs::copy(newest.join("manifest.json"), copy.join("manifest.json")).unwrap();
        fs::write(copy.join(DATABASE), b"not a database").unwrap();
        assert!(verify(&copy).is_err());

        drop(store);
        let restored = dir.join("restored.db");
        restore(&newest, &restored).unwrap();
        let store = Store::local(&restored).await.unwrap();
        assert!(store.find_job(job.id).await.unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }
}
