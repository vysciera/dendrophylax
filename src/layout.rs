//! Where Dendrophylax keeps things on disk, under the data root:
//!
//! ```text
//! applications/<app>/data/                 persistent data (bind-mounted)
//! applications/<app>/snapshots/<id>.tar.gz
//! applications/<app>/secrets/<hash>/       secret files for one container generation
//! releases/<app>/<release>/site/           static release (read-only)
//! releases/<app>/<release>/source.zip      source release
//! staging/                                 uploads in progress
//! builds/                                  build contexts and CLI scratch space
//! ```

use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Layout {
    root: PathBuf,
    docker_root: PathBuf,
}

impl Layout {
    pub fn new(root: impl Into<PathBuf>, docker_root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            docker_root: docker_root.into(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn create_dirs(&self) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        for dir in [&self.root, &self.applications(), &self.releases(), &self.staging(), &self.builds()] {
            std::fs::create_dir_all(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    pub fn applications(&self) -> PathBuf {
        self.root.join("applications")
    }

    pub fn app_dir(&self, app_id: &str) -> PathBuf {
        self.applications().join(app_id)
    }

    pub fn data_dir(&self, app_id: &str) -> PathBuf {
        self.app_dir(app_id).join("data")
    }

    pub fn snapshots_dir(&self, app_id: &str) -> PathBuf {
        self.app_dir(app_id).join("snapshots")
    }

    pub fn snapshot_file(&self, app_id: &str, snapshot_id: &str) -> PathBuf {
        self.snapshots_dir(app_id).join(format!("{snapshot_id}.tar.gz"))
    }

    pub fn secrets_root(&self, app_id: &str) -> PathBuf {
        self.app_dir(app_id).join("secrets")
    }

    pub fn secrets_dir(&self, app_id: &str, generation: &str) -> PathBuf {
        self.secrets_root(app_id).join(generation)
    }

    pub fn releases(&self) -> PathBuf {
        self.root.join("releases")
    }

    pub fn release_dir(&self, app_id: &str, release_id: &str) -> PathBuf {
        self.releases().join(app_id).join(release_id)
    }

    pub fn static_site(&self, app_id: &str, release_id: &str) -> PathBuf {
        self.release_dir(app_id, release_id).join("site")
    }

    pub fn source_zip(&self, app_id: &str, release_id: &str) -> PathBuf {
        self.release_dir(app_id, release_id).join("source.zip")
    }

    pub fn staging(&self) -> PathBuf {
        self.root.join("staging")
    }

    pub fn builds(&self) -> PathBuf {
        self.root.join("builds")
    }

    /// The path Docker sees for a path under the data root, for bind mounts.
    pub fn docker_path(&self, path: &Path) -> Result<PathBuf, String> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| format!("{} is outside the data root", path.display()))?;
        Ok(self.docker_root.join(relative))
    }
}
