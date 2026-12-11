//! Creating releases: uploads go staging -> SHA-256 check -> safe extraction ->
//! an immutable release directory -> a release record.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use thiserror::Error;

use crate::{
    archive::{self, ArchiveError, Limits},
    domain::release::{Release, ReleaseSource, new_release_id, validate_digest, validate_image_ref},
    layout::Layout,
    storage::{StorageError, Store},
    util::{now_ms, sha256::is_hex_digest},
};

#[derive(Debug, Error)]
pub enum ReleaseError {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Archive(#[from] ArchiveError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Static,
    Source,
}

/// An uploaded file in the staging directory, with its measured digest.
pub struct StagedUpload {
    pub path: PathBuf,
    pub sha256: String,
    pub size: u64,
}

pub struct Releases {
    layout: Layout,
    store: Arc<Store>,
    limits: Limits,
}

impl Releases {
    pub fn new(layout: Layout, store: Arc<Store>) -> Self {
        Self {
            layout,
            store,
            limits: Limits::default(),
        }
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// A fresh path in the staging directory for an upload.
    pub fn staging_path(&self) -> PathBuf {
        self.layout
            .staging()
            .join(format!("upload-{}", crate::util::token24()))
    }

    /// Turns a staged archive into a release. The staged file is consumed.
    pub async fn create_from_archive(
        &self,
        app_id: &str,
        kind: ArchiveKind,
        upload: StagedUpload,
        expected_sha256: &str,
        version: Option<String>,
    ) -> Result<Release, ReleaseError> {
        let result = self
            .stage_archive(app_id, kind, &upload, expected_sha256, version)
            .await;
        let _ = fs::remove_file(&upload.path);
        result
    }

    async fn stage_archive(
        &self,
        app_id: &str,
        kind: ArchiveKind,
        upload: &StagedUpload,
        expected_sha256: &str,
        version: Option<String>,
    ) -> Result<Release, ReleaseError> {
        let expected = expected_sha256.trim().trim_start_matches("sha256:").to_ascii_lowercase();
        if !is_hex_digest(&expected) {
            return Err(ReleaseError::Invalid("sha256 must be 64 hex digits".into()));
        }
        if expected != upload.sha256 {
            return Err(ReleaseError::Invalid(format!(
                "upload sha256 {} does not match the expected {expected}",
                upload.sha256
            )));
        }
        let version = clean_version(version)?;

        let release = Release {
            id: new_release_id(),
            app_id: app_id.to_string(),
            source: match kind {
                ArchiveKind::Static => ReleaseSource::Static,
                ArchiveKind::Source => ReleaseSource::Source,
            },
            version,
            sha256: Some(upload.sha256.clone()),
            size_bytes: upload.size as i64,
            created_at: now_ms(),
        };

        let layout = self.layout.clone();
        let limits = self.limits;
        let archive = upload.path.clone();
        let app = app_id.to_string();
        let id = release.id.clone();
        tokio::task::spawn_blocking(move || install_archive(&layout, &app, &id, kind, &archive, limits))
            .await
            .map_err(|e| ReleaseError::Invalid(format!("release task failed: {e}")))??;

        if let Err(error) = self.store.insert_release(release.clone()).await {
            remove_release_dir(&self.layout.release_dir(app_id, &release.id));
            return Err(error.into());
        }
        Ok(release)
    }

    /// Records a registry-image release.
    pub async fn create_image(
        &self,
        app_id: &str,
        image: &str,
        digest: Option<String>,
        version: Option<String>,
    ) -> Result<Release, ReleaseError> {
        validate_image_ref(image).map_err(ReleaseError::Invalid)?;
        let digest = digest.map(|d| d.trim().to_ascii_lowercase()).filter(|d| !d.is_empty());
        if let Some(digest) = &digest {
            validate_digest(digest).map_err(ReleaseError::Invalid)?;
            if image.contains('@') {
                return Err(ReleaseError::Invalid("give the digest in the image or in digest, not both".into()));
            }
        }
        let release = Release {
            id: new_release_id(),
            app_id: app_id.to_string(),
            source: ReleaseSource::Image {
                image: image.trim().to_string(),
                digest,
            },
            version: clean_version(version)?,
            sha256: None,
            size_bytes: 0,
            created_at: now_ms(),
        };
        self.store.insert_release(release.clone()).await?;
        Ok(release)
    }

}

/// Deletes a release's files (they are read-only on disk).
pub fn remove_release_files(layout: &Layout, release: &Release) {
    remove_release_dir(&layout.release_dir(&release.app_id, &release.id));
}

fn clean_version(version: Option<String>) -> Result<Option<String>, ReleaseError> {
    let version = version.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    if let Some(v) = &version
        && (v.len() > 64 || v.chars().any(|c| c.is_control()))
    {
        return Err(ReleaseError::Invalid("version must be at most 64 printable characters".into()));
    }
    Ok(version)
}

fn install_archive(
    layout: &Layout,
    app_id: &str,
    release_id: &str,
    kind: ArchiveKind,
    archive: &Path,
    limits: Limits,
) -> Result<(), ReleaseError> {
    let work = layout.staging().join(format!("extract-{release_id}"));
    let result = (|| {
        let extracted = work.join("x");
        archive::extract_zip(archive, &extracted, limits)?;
        let target = layout.release_dir(app_id, release_id);
        fs::create_dir_all(target.parent().expect("release dir has a parent"))?;
        let staged = work.join("release");
        fs::create_dir_all(&staged)?;
        match kind {
            ArchiveKind::Static => {
                let root = archive::find_root(&extracted, "index.html")?;
                fs::rename(&root, staged.join("site"))?;
            }
            ArchiveKind::Source => {
                // Validated now so a bad upload fails at once; the build re-extracts it.
                archive::find_root(&extracted, "Dockerfile")?;
                fs::copy(archive, staged.join("source.zip"))?;
            }
        }
        make_read_only(&staged)?;
        fs::rename(&staged, &target)?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&work);
    result
}

/// Releases are immutable: directories 0555, files 0444 (readable by the
/// unprivileged static server).
fn make_read_only(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            make_read_only(&entry?.path())?;
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o555))
    } else if meta.is_file() {
        let executable = meta.permissions().mode() & 0o111 != 0;
        fs::set_permissions(path, fs::Permissions::from_mode(if executable { 0o555 } else { 0o444 }))
    } else {
        Ok(())
    }
}

fn remove_release_dir(path: &Path) {
    fn writable(path: &Path) {
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.is_dir()
        {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    writable(&entry.path());
                }
            }
        }
    }
    writable(path);
    let _ = fs::remove_dir_all(path);
}
