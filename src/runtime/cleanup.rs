//! Host-wide cleanup and garbage collection. Runs as a job that holds the
//! host-wide lock, so no deploy is in progress.

use std::{
    collections::{HashMap, HashSet},
    fs,
    os::unix::fs::PermissionsExt,
    time::{Duration, SystemTime},
};

use crate::{
    domain::{
        release::ReleaseSource,
        spec::DesiredState,
        status::CleanupReport,
    },
    util::now_ms,
    worker::{ExecutionError, JobContext},
};

use super::{
    LABEL_APP, LABEL_CONFIG, LABEL_EPHEMERAL, MANAGED_LABEL, Runtime, container_name, local_image,
};

impl Runtime {
    pub async fn cleanup(&self, ctx: &JobContext) -> Result<CleanupReport, ExecutionError> {
        let mut report = CleanupReport::default();
        let apps = self.store.list_applications().await?;
        let live: HashMap<&str, DesiredState> = apps
            .iter()
            .filter(|a| a.spec.desired != DesiredState::Absent)
            .map(|a| (a.id.as_str(), a.spec.desired))
            .collect();

        ctx.stage("containers", "removing probes, stale candidates and orphans").await;
        let containers = self.docker.list_containers(MANAGED_LABEL).await?;
        let names: HashSet<String> = containers
            .iter()
            .flat_map(|c| c.names.iter().map(|n| n.trim_start_matches('/').to_string()))
            .collect();
        for container in &containers {
            let app = container.labels.get(LABEL_APP).map(String::as_str).unwrap_or_default();
            let stable = container_name(app);
            let name = container.names.first().map(|n| n.trim_start_matches('/')).unwrap_or_default();
            let remove = container.labels.get(LABEL_EPHEMERAL).is_some_and(|v| v == "true")
                || name.ends_with("-candidate")
                || (name.ends_with("-previous") && names.contains(&stable))
                || !live.contains_key(app);
            if remove {
                self.docker.stop_container(&container.id, 2).await?;
                self.docker.remove_container(&container.id).await?;
                report.removed_containers += 1;
            }
        }

        for network in self.docker.list_networks(MANAGED_LABEL).await? {
            let app = network.labels.get(LABEL_APP).map(String::as_str).unwrap_or_default();
            if !live.contains_key(app) {
                self.docker.disconnect_network(&network.name, &self.settings.caddy_container).await?;
                self.docker.remove_network(&network.name).await?;
                report.removed_networks += 1;
            }
        }

        ctx.stage("history", "pruning old revisions and releases").await;
        report.removed_revisions = self.store.prune_revisions(self.settings.revision_retention).await?;
        let referenced = self.store.referenced_release_ids().await?;
        let releases = self.store.list_releases(None).await?;
        let grace = self.settings.release_grace.as_millis() as i64;
        let mut needed_images: HashSet<String> = HashSet::from([self.settings.static_image.clone()]);
        for release in &releases {
            if referenced.contains(&release.id) {
                match &release.source {
                    ReleaseSource::Image { image, digest } => {
                        needed_images.insert(match digest {
                            Some(digest) => format!("{image}@{digest}"),
                            None => image.clone(),
                        });
                    }
                    ReleaseSource::Source => {
                        needed_images.insert(local_image(&release.app_id, &release.id));
                    }
                    ReleaseSource::Static => {}
                }
            } else if now_ms() - release.created_at > grace {
                crate::releases::remove_release_files(&self.layout, release);
                self.store.delete_release(release.id.clone()).await?;
                report.removed_releases += 1;
            }
        }

        ctx.stage("images", "removing images no retained revision uses").await;
        for image in self.store.list_images().await? {
            if needed_images.contains(&image) {
                continue;
            }
            // Docker refuses while a container uses the image; try again next time.
            if self.docker.remove_image(&image).await.unwrap_or(false) {
                self.store.forget_image(image).await?;
                report.removed_images += 1;
            }
        }

        ctx.stage("snapshots", "pruning snapshots beyond retention").await;
        for app in &apps {
            report.removed_snapshots += self.prune_snapshots(&app.id, "").await?;
            // Secret files: keep only the generation the stable container uses.
            let generation = self
                .docker
                .inspect_container(&container_name(&app.id))
                .await?
                .and_then(|c| c.labels.get(LABEL_CONFIG).map(|k| k.chars().take(16).collect::<String>()));
            if let Ok(entries) = fs::read_dir(self.layout.secrets_root(&app.id)) {
                for entry in entries.flatten() {
                    if Some(entry.file_name().to_string_lossy().into_owned()) != generation {
                        let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700));
                        let _ = fs::remove_dir_all(entry.path());
                    }
                }
            }
        }

        for dir in [self.layout.staging(), self.layout.builds()] {
            remove_stale(&dir, Duration::from_secs(3600));
        }

        report.completed_at = now_ms();
        self.mark_cleanup();
        Ok(report)
    }
}

/// Removes entries of `dir` older than `age` (abandoned uploads and builds).
fn remove_stale(dir: &std::path::Path, age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let cutoff = SystemTime::now() - age;
    for entry in entries.flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff);
        if old {
            let path = entry.path();
            if path.is_dir() {
                let _ = fs::remove_dir_all(path);
            } else {
                let _ = fs::remove_file(path);
            }
        }
    }
}

