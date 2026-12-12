//! One-off commands (restart, snapshot, restore, data reset) and read-only views.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use crate::{
    archive,
    domain::{
        release::Runtime as RuntimeKind,
        spec::DesiredState,
        status::{DataReset, RuntimeStatus, Snapshot, StorageInfo},
    },
    storage::Application,
    util::{now_ms, ordered_token},
    worker::{ExecutionError, JobContext},
};

use super::{LABEL_RELEASE, LABEL_REVISION, Runtime, container_name, fail};

impl Runtime {
    async fn app(&self, app_id: &str) -> Result<Application, ExecutionError> {
        self.store
            .get_application(app_id.to_string())
            .await?
            .ok_or_else(|| fail(format!("application {app_id} has no stored spec")))
    }

    /// Container applications only: static sites have no data.
    async fn container_app(&self, app_id: &str) -> Result<Application, ExecutionError> {
        let app = self.app(app_id).await?;
        let release = match &app.spec.release {
            Some(id) => self.store.get_release(id.clone()).await?,
            None => None,
        };
        match release.map(|r| r.source.runtime()) {
            Some(RuntimeKind::Container) => Ok(app),
            Some(RuntimeKind::Static) => Err(fail("static sites have no persistent data")),
            None => {
                // Absent applications may have lost their release; data may still be there.
                if self.layout.data_dir(app_id).exists() {
                    Ok(app)
                } else {
                    Err(fail("application has no persistent data"))
                }
            }
        }
    }

    /// Archives the application's data directory as a snapshot, then prunes
    /// snapshots beyond the retention count.
    pub(crate) async fn snapshot_data(
        &self,
        app_id: &str,
        reason: &str,
        revision: Option<i64>,
        release_id: Option<String>,
    ) -> Result<Snapshot, ExecutionError> {
        let data = self.layout.data_dir(app_id);
        let dir = self.layout.snapshots_dir(app_id);
        let exclude = self.snapshot_exclusions(app_id).await;
        let id = format!("snap_{}", ordered_token());
        let file = self.layout.snapshot_file(app_id, &id);
        let temp = dir.join(format!(".{id}.partial"));
        let size = {
            let (data, dir, file, temp) = (data.clone(), dir.clone(), file.clone(), temp.clone());
            tokio::task::spawn_blocking(move || -> Result<u64, String> {
                fs::create_dir_all(&data).map_err(|e| e.to_string())?;
                fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
                let result = archive::write_snapshot(&data, &temp, &exclude)
                    .map_err(|e| e.to_string())
                    .and_then(|size| fs::rename(&temp, &file).map(|()| size).map_err(|e| e.to_string()));
                if result.is_err() {
                    let _ = fs::remove_file(&temp);
                }
                result
            })
            .await
            .map_err(|e| fail(format!("snapshot task failed: {e}")))?
            .map_err(|e| fail(format!("snapshot failed: {e}")))?
        };
        let reason = reason.trim();
        let snapshot = Snapshot {
            id,
            app_id: app_id.to_string(),
            reason: if reason.is_empty() { "manual".into() } else { crate::util::truncate(reason, 200).to_string() },
            revision,
            release_id,
            size_bytes: size as i64,
            created_at: now_ms(),
        };
        if let Err(error) = self.store.insert_snapshot(snapshot.clone()).await {
            let _ = fs::remove_file(&file);
            return Err(error.into());
        }
        if let Err(error) = self.prune_snapshots(app_id, &snapshot.id).await {
            tracing::warn!(app = app_id, error = %error.message, "failed to prune snapshots");
        }
        Ok(snapshot)
    }

    /// The current spec's snapshot exclusions, as relative paths.
    async fn snapshot_exclusions(&self, app_id: &str) -> Vec<PathBuf> {
        match self.store.get_application(app_id.to_string()).await {
            Ok(Some(app)) => app.spec.snapshot_exclude().into_iter().map(PathBuf::from).collect(),
            _ => Vec::new(),
        }
    }

    /// Deletes the oldest snapshots beyond the retention count, never `keep`.
    pub(crate) async fn prune_snapshots(&self, app_id: &str, keep: &str) -> Result<usize, ExecutionError> {
        let snapshots = self.store.list_snapshots(app_id.to_string()).await?;
        let mut removed = 0;
        for snapshot in snapshots.iter().skip(self.settings.snapshot_retention.max(1)) {
            if snapshot.id == keep {
                continue;
            }
            let _ = fs::remove_file(self.layout.snapshot_file(app_id, &snapshot.id));
            self.store.delete_snapshot(snapshot.id.clone()).await?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Replaces the data directory with a snapshot's contents. The runtime
    /// must be stopped.
    pub(crate) async fn restore_data(&self, app_id: &str, snapshot_id: &str, ctx: &JobContext) -> Result<Snapshot, ExecutionError> {
        let snapshot = self
            .store
            .get_snapshot(app_id.to_string(), snapshot_id.to_string())
            .await?
            .ok_or_else(|| fail(format!("snapshot {snapshot_id} not found")))?;
        ctx.stage("restoring", format!("restoring data from {snapshot_id}")).await;
        let archive_path = self.layout.snapshot_file(app_id, snapshot_id);
        let app_dir = self.layout.app_dir(app_id);
        let data = self.layout.data_dir(app_id);
        let exclude = self.snapshot_exclusions(app_id).await;
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let token = crate::util::token24();
            let staged = app_dir.join(format!(".restore-{token}"));
            let old = app_dir.join(format!(".old-data-{token}"));
            if let Err(error) = archive::restore_snapshot(&archive_path, &staged) {
                let _ = fs::remove_dir_all(&staged);
                return Err(error.to_string());
            }
            // Excluded paths stay as they are now, not as the snapshot had them.
            if let Err(error) = carry_over(&data, &staged, &exclude) {
                let _ = fs::remove_dir_all(&staged);
                return Err(error);
            }
            if data.exists() {
                fs::rename(&data, &old).map_err(|e| e.to_string())?;
            }
            if let Err(error) = fs::rename(&staged, &data) {
                let _ = fs::rename(&old, &data);
                return Err(error.to_string());
            }
            let _ = fs::set_permissions(&data, fs::Permissions::from_mode(0o777));
            let _ = fs::remove_dir_all(&old);
            Ok(())
        })
        .await
        .map_err(|e| fail(format!("restore task failed: {e}")))?
        .map_err(|e| fail(format!("restore {snapshot_id}: {e}")))?;
        Ok(snapshot)
    }

    pub async fn restart(&self, app_id: &str, ctx: &JobContext) -> Result<RuntimeStatus, ExecutionError> {
        let app = self.app(app_id).await?;
        if app.spec.desired != DesiredState::Running {
            return Err(fail("only a running application can be restarted"));
        }
        let name = container_name(app_id);
        if self.docker.inspect_container(&name).await?.is_none() {
            return Err(fail("the runtime container does not exist; reconcile the application"));
        }
        ctx.stage("restarting", "restarting the runtime").await;
        self.docker.restart_container(&name, 15).await?;
        let mut status = self.observe(app_id, "running", true).await;
        if let Some(path) = self.health_path(&app).await {
            let timeout = app.spec.health_timeout();
            match self.probe(Some(ctx), app_id, &name, &path, timeout).await {
                Ok(()) => status.health = Some("healthy".into()),
                Err(error) => {
                    status.health = Some("unhealthy".into());
                    status.error = Some(error);
                }
            }
        }
        self.set_status(status.clone());
        if let Err(error) = self.refresh_routes().await {
            tracing::warn!(%error, "failed to refresh routes after restart");
        }
        match &status.error {
            Some(error) if status.health.as_deref() == Some("unhealthy") => {
                Err(fail(format!("restarted, but unhealthy: {error}")))
            }
            _ => Ok(status),
        }
    }

    async fn health_path(&self, app: &crate::storage::Application) -> Option<String> {
        if let Some(health) = &app.spec.health {
            return Some(health.path.clone());
        }
        let release = self.store.get_release(app.spec.release.clone()?).await.ok()??;
        (release.source.runtime() == RuntimeKind::Static).then(|| "/".to_string())
    }

    /// Takes a consistent snapshot: the runtime is stopped while its data is archived.
    pub async fn snapshot(&self, app_id: &str, reason: &str, ctx: &JobContext) -> Result<Snapshot, ExecutionError> {
        let app = self.container_app(app_id).await?;
        let name = container_name(app_id);
        let container = self.docker.inspect_container(&name).await?;
        let running = container.as_ref().is_some_and(|c| c.running);
        if running {
            ctx.stage("stopping", "stopping the runtime for a consistent snapshot").await;
            self.docker.stop_container(&name, app.spec.stop_timeout()).await?;
        }
        ctx.stage("snapshotting", "archiving application data").await;
        let revision = container.as_ref().and_then(|c| c.labels.get(LABEL_REVISION)?.parse().ok());
        let release = container.as_ref().and_then(|c| c.labels.get(LABEL_RELEASE).cloned());
        let result = self.snapshot_data(app_id, reason, revision, release).await;
        if running {
            ctx.stage("starting", "starting the runtime again").await;
            self.docker.start_container(&name).await?;
        }
        result
    }

    /// Restores a snapshot: stops the runtime, swaps the data, and starts it again.
    pub async fn restore(&self, app_id: &str, snapshot_id: &str, ctx: &JobContext) -> Result<Snapshot, ExecutionError> {
        let app = self.container_app(app_id).await?;
        let name = container_name(app_id);
        let running = self.docker.inspect_container(&name).await?.is_some_and(|c| c.running);
        if running {
            ctx.stage("stopping", "stopping the runtime before the restore").await;
            self.docker.stop_container(&name, app.spec.stop_timeout()).await?;
        }
        let result = self.restore_data(app_id, snapshot_id, ctx).await;
        if running {
            ctx.stage("starting", "starting the runtime again").await;
            self.docker.start_container(&name).await?;
        }
        let status = self.observe(app_id, "running", false).await;
        self.set_status(status);
        result
    }

    /// Empties the data directory, optionally after a recovery snapshot.
    pub async fn reset_data(&self, app_id: &str, snapshot_first: bool, ctx: &JobContext) -> Result<DataReset, ExecutionError> {
        let app = self.container_app(app_id).await?;
        let name = container_name(app_id);
        let container = self.docker.inspect_container(&name).await?;
        let running = container.as_ref().is_some_and(|c| c.running);
        if running {
            ctx.stage("stopping", "stopping the runtime before the data reset").await;
            self.docker.stop_container(&name, app.spec.stop_timeout()).await?;
        }
        let restart = |error: ExecutionError| async {
            if running {
                let _ = self.docker.start_container(&name).await;
            }
            error
        };
        let mut snapshot_id = None;
        if snapshot_first {
            ctx.stage("snapshotting", "taking a recovery snapshot").await;
            let revision = container.as_ref().and_then(|c| c.labels.get(LABEL_REVISION)?.parse().ok());
            let release = container.as_ref().and_then(|c| c.labels.get(LABEL_RELEASE).cloned());
            match self.snapshot_data(app_id, "pre-reset", revision, release).await {
                Ok(snapshot) => snapshot_id = Some(snapshot.id),
                Err(error) => return Err(restart(error).await),
            }
        }
        ctx.stage("resetting", "clearing persistent data").await;
        let data = self.layout.data_dir(app_id);
        let cleared = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            if let Ok(entries) = fs::read_dir(&data) {
                for entry in entries {
                    let path = entry?.path();
                    if path.is_dir() && !path.is_symlink() {
                        fs::remove_dir_all(&path)?;
                    } else {
                        fs::remove_file(&path)?;
                    }
                }
            }
            fs::create_dir_all(&data)?;
            fs::set_permissions(&data, fs::Permissions::from_mode(0o777))
        })
        .await
        .map_err(|e| fail(format!("reset task failed: {e}")))?;
        if let Err(error) = cleared {
            return Err(restart(fail(format!("clear data: {error}"))).await);
        }
        if running {
            ctx.stage("starting", "starting the runtime with empty data").await;
            self.docker.start_container(&name).await?;
            if let Some(path) = self.health_path(&app).await {
                self.probe(Some(ctx), app_id, &name, &path, app.spec.health_timeout())
                    .await
                    .map_err(fail)?;
            }
        }
        let message = match &snapshot_id {
            Some(id) => format!("persistent data reset; recovery snapshot {id}"),
            None => "persistent data reset".to_string(),
        };
        Ok(DataReset { snapshot_id, message })
    }

    /// Live status, with CPU and memory, merged with what the last operation learned.
    pub async fn app_status(&self, app_id: &str) -> Result<RuntimeStatus, ExecutionError> {
        let app = self.app(app_id).await?;
        let mut status = self.observe(app_id, app.spec.desired.as_str(), true).await;
        if let Some(previous) = self.cached_status(app_id) {
            status.warnings = previous.warnings;
            if status.health.is_none() && status.state == "running" {
                status.health = previous.health;
            }
            if status.error.is_none() && previous.revision == status.revision {
                status.error = previous.error;
            }
        }
        Ok(status)
    }

    pub async fn logs(&self, app_id: &str, tail: usize) -> Result<String, ExecutionError> {
        self.app(app_id).await?;
        let name = container_name(app_id);
        if self.docker.inspect_container(&name).await?.is_none() {
            return Ok(String::new());
        }
        Ok(self.docker.logs(&name, tail.clamp(1, 5000)).await?)
    }

    pub async fn storage(&self, app_id: &str) -> Result<StorageInfo, ExecutionError> {
        let app = self.app(app_id).await?;
        let snapshots = self.store.list_snapshots(app_id.to_string()).await?;
        let data = self.layout.data_dir(app_id);
        let data_bytes = tokio::task::spawn_blocking(move || archive::directory_size(&data))
            .await
            .unwrap_or(0);
        Ok(StorageInfo {
            app_id: app_id.to_string(),
            container_path: app.spec.routed_service().and_then(|s| s.persistent_path.clone()),
            host_path: self
                .layout
                .docker_path(&self.layout.data_dir(app_id))
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            data_bytes: data_bytes as i64,
            snapshot_bytes: snapshots.iter().map(|s| s.size_bytes).sum(),
            snapshot_retention: self.settings.snapshot_retention,
            snapshots,
        })
    }

    /// The snapshot to restore when rolling back to `revision`: the newest one
    /// holding that revision's data.
    pub async fn snapshot_for_revision(&self, app_id: &str, revision: i64) -> Result<Option<Snapshot>, ExecutionError> {
        Ok(self
            .store
            .list_snapshots(app_id.to_string())
            .await?
            .into_iter()
            .find(|s| s.revision == Some(revision)))
    }
}

/// Moves each excluded path from the live data into the staged restore,
/// replacing whatever the snapshot held there.
fn carry_over(data: &Path, staged: &Path, exclude: &[PathBuf]) -> Result<(), String> {
    for relative in exclude {
        let live = data.join(relative);
        if fs::symlink_metadata(&live).is_err() {
            continue;
        }
        let target = staged.join(relative);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(&target).map_err(|e| e.to_string())?,
            Ok(_) => fs::remove_file(&target).map_err(|e| e.to_string())?,
            Err(_) => {}
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::rename(&live, &target).map_err(|e| format!("keep {}: {e}", relative.display()))?;
    }
    Ok(())
}
