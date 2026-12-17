//! Reconciling one application with its current spec revision.

use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::PathBuf};

use serde_json::json;

use crate::{
    archive,
    docker::{ContainerInfo, ContainerSpec},
    domain::{
        job::JobResult,
        release::{Release, ReleaseSource, Runtime as RuntimeKind},
        spec::{ApplicationSpec, DesiredState},
        status::{DeploymentRecord, RuntimeStatus},
    },
    process::Command,
    storage::Application,
    util::sha256::{Sha256, digest_hex},
    worker::{ExecutionError, JobContext, Outcome},
};

use super::{
    LABEL_APP, LABEL_CONFIG, LABEL_MANAGED, LABEL_RELEASE, LABEL_REVISION, LABEL_ROLE, LABEL_SERVICE, Runtime,
    SECRETS_MOUNT, candidate_name, container_name, fail, local_image, network_name, previous_name, short_id,
    strip_timestamps,
};

/// Everything needed to run one revision.
pub(crate) struct Plan {
    pub app_id: String,
    pub revision: i64,
    pub spec: ApplicationSpec,
    pub release: Release,
    pub kind: RuntimeKind,
    pub image: String,
    /// Hash of everything that shapes the container; equal keys need no redeploy.
    pub key: String,
    /// Secrets mounted as files.
    pub secrets: Vec<(String, String)>,
    /// Secrets injected as environment variables.
    pub secret_env: Vec<(String, String)>,
    pub health_path: Option<String>,
    pub health_timeout: u32,
}

impl Plan {
    fn generation(&self) -> &str {
        &self.key[..16]
    }

    fn record(&self, action: &str, ok: bool, message: impl Into<String>) -> DeploymentRecord {
        DeploymentRecord {
            action: action.into(),
            status: if ok { "success" } else { "failed" }.into(),
            revision: self.revision,
            previous_revision: None,
            release_id: Some(self.release.id.clone()),
            previous_release_id: None,
            snapshot_id: None,
            container_id: None,
            message: message.into(),
        }
    }
}

fn record_for(app: &Application, action: &str, ok: bool, message: impl Into<String>) -> DeploymentRecord {
    DeploymentRecord {
        action: action.into(),
        status: if ok { "success" } else { "failed" }.into(),
        revision: app.current_revision,
        previous_revision: None,
        release_id: app.spec.release.clone(),
        previous_release_id: None,
        snapshot_id: None,
        container_id: None,
        message: message.into(),
    }
}

fn failed_with(record: DeploymentRecord) -> ExecutionError {
    let message = record.message.clone();
    ExecutionError::new(message).with_result(JobResult {
        deployment: Some(record),
        ..JobResult::default()
    })
}

impl Runtime {
    /// Makes the host match the application's current revision. With
    /// `restore`, the given snapshot replaces the application's data first
    /// (rollback). `retry` deploys even a configuration that failed before.
    pub async fn reconcile(
        &self,
        app_id: &str,
        restore: Option<&str>,
        retry: bool,
        ctx: &JobContext,
    ) -> Result<Outcome, ExecutionError> {
        let app = self
            .store
            .get_application(app_id.to_string())
            .await?
            .ok_or_else(|| fail(format!("application {app_id} has no stored spec")))?;
        ctx.stage("reconciling", format!("revision {} wants {}", app.current_revision, app.spec.desired.as_str()))
            .await;
        self.recover_handoff(app_id).await?;

        let result = match app.spec.desired {
            DesiredState::Absent => self.remove_app(&app, ctx).await,
            DesiredState::Stopped => self.stop_app(&app, restore, ctx).await,
            DesiredState::Running => {
                if retry {
                    self.unpause(app_id);
                }
                self.deploy(&app, restore, ctx).await
            }
        };

        // Record what is actually there now, whatever happened.
        let mut status = self.observe(app_id, app.spec.desired.as_str(), false).await;
        match &result {
            Ok((_, health)) => {
                if let Some(health) = health {
                    status.health = Some(health.clone());
                }
            }
            Err(error) => {
                status.error = Some(error.message.clone());
                if status.state == "running" {
                    // The previous runtime was kept: keep its earlier health.
                    status.health = self.cached_status(app_id).and_then(|s| s.health).or(status.health);
                }
            }
        }
        if app.spec.desired == DesiredState::Absent && result.is_ok() {
            self.forget_status(app_id);
        } else {
            self.set_status(status.clone());
        }

        ctx.stage("routing", "updating Caddy routes").await;
        let routes = self.refresh_routes().await;

        match result {
            Ok((record, _)) => {
                let message = record.message.clone();
                let result = JobResult {
                    deployment: Some(record),
                    runtime: Some(status),
                    ..JobResult::default()
                };
                match routes {
                    Ok(()) => Ok(Outcome::message(message).with_result(result)),
                    Err(error) => Err(fail(format!("routes not applied: {error}")).with_result(result)),
                }
            }
            Err(mut error) => {
                let mut result = error.result.take().map(|r| *r).unwrap_or_default();
                result.runtime = Some(status);
                if let Err(route_error) = routes {
                    error.message = format!("{}; routes not applied: {route_error}", error.message);
                }
                Err(error.with_result(result))
            }
        }
    }

    /// Finishes a candidate hand-off that was interrupted: if only the
    /// `-previous` container exists, it becomes the stable one again.
    async fn recover_handoff(&self, app_id: &str) -> Result<(), ExecutionError> {
        let stable = container_name(app_id);
        if self.docker.inspect_container(&stable).await?.is_some() {
            return Ok(());
        }
        let previous = previous_name(app_id);
        if self.docker.inspect_container(&previous).await?.is_some() {
            self.docker.remove_container(&candidate_name(app_id)).await?;
            self.docker.rename_container(&previous, &stable).await?;
            tracing::warn!(app = app_id, "recovered an interrupted hand-off");
        }
        Ok(())
    }

    /// Learns every application's state from Docker, without changing
    /// anything. Run at startup so routes to healthy applications stay up
    /// while the boot reconcile verifies them.
    pub async fn seed_statuses(&self) -> Result<(), ExecutionError> {
        for app in self.store.list_applications().await? {
            let status = self.observe(&app.id, app.spec.desired.as_str(), false).await;
            self.set_status(status);
        }
        Ok(())
    }

    /// Inspects the stable container now.
    pub(crate) async fn observe(&self, app_id: &str, desired: &str, with_stats: bool) -> RuntimeStatus {
        match self.docker.inspect_container(&container_name(app_id)).await {
            Ok(Some(container)) => {
                let mut status = self.status_from(app_id, desired, &container);
                if with_stats
                    && container.running
                    && let Ok(stats) = self.docker.stats(&container_name(app_id)).await
                {
                    status.memory_bytes = Some(stats.memory_bytes);
                    status.cpu_percent = Some(stats.cpu_percent);
                }
                status
            }
            Ok(None) => match desired {
                "running" => RuntimeStatus::failed(app_id, desired, "runtime container is missing"),
                "absent" => RuntimeStatus::new(app_id, desired, "absent"),
                _ => RuntimeStatus::new(app_id, desired, "stopped"),
            },
            Err(error) => RuntimeStatus::failed(app_id, desired, error.message),
        }
    }

    async fn stop_app(
        &self,
        app: &Application,
        restore: Option<&str>,
        ctx: &JobContext,
    ) -> Result<(DeploymentRecord, Option<String>), ExecutionError> {
        let name = container_name(&app.id);
        self.docker.remove_container(&candidate_name(&app.id)).await?;
        let container = self.docker.inspect_container(&name).await?;
        let mut record = record_for(app, "noop", true, "already stopped");
        if container.as_ref().is_some_and(|c| c.running) {
            ctx.stage("stopping", "stopping runtime").await;
            self.docker.stop_container(&name, app.spec.stop_timeout()).await?;
            record = record_for(app, "stop", true, "runtime stopped");
        }
        if let Some(snapshot) = restore {
            let revision = container.as_ref().and_then(revision_label);
            let safety = self.snapshot_data(&app.id, "pre-rollback", revision, None).await?;
            self.restore_data(&app.id, snapshot, ctx).await?;
            record.snapshot_id = Some(safety.id);
            record.message = format!("{}; data restored from {snapshot}", record.message);
        }
        Ok((record, None))
    }

    async fn remove_app(
        &self,
        app: &Application,
        ctx: &JobContext,
    ) -> Result<(DeploymentRecord, Option<String>), ExecutionError> {
        let stable = container_name(&app.id);
        let existing = self.docker.inspect_container(&stable).await?;
        let mut record = record_for(app, "remove", true, "application removed; data and snapshots kept");
        ctx.stage("removing", "removing runtime containers").await;
        if let Some(container) = &existing {
            if container.running {
                self.docker.stop_container(&stable, app.spec.stop_timeout()).await?;
            }
            if fs::read_dir(self.layout.data_dir(&app.id)).is_ok_and(|mut d| d.next().is_some()) {
                let snapshot = self
                    .snapshot_data(&app.id, "pre-remove", revision_label(container), container.labels.get(LABEL_RELEASE).cloned())
                    .await?;
                record.snapshot_id = Some(snapshot.id);
            }
        }
        for name in [stable, candidate_name(&app.id), previous_name(&app.id)] {
            self.docker.remove_container(&name).await?;
        }
        let network = network_name(&app.id);
        self.docker.disconnect_network(&network, &self.settings.caddy_container).await?;
        self.docker.remove_network(&network).await?;
        let _ = fs::remove_dir_all(self.layout.secrets_root(&app.id));
        self.unpause(&app.id);
        Ok((record, None))
    }

    pub(crate) async fn plan(&self, app: &Application) -> Result<Plan, ExecutionError> {
        let spec = app.spec.clone();
        let release_id = spec.release.clone().ok_or_else(|| fail("the spec names no release"))?;
        let release = self
            .store
            .get_release(release_id.clone())
            .await?
            .ok_or_else(|| fail(format!("release {release_id} does not exist")))?;
        if release.app_id != app.id {
            return Err(fail(format!("release {release_id} belongs to another application")));
        }
        let kind = release.source.runtime();
        spec.validate(Some(kind)).map_err(fail)?;
        let image = match &release.source {
            ReleaseSource::Static => self.settings.static_image.clone(),
            ReleaseSource::Image { image, digest: Some(digest) } => format!("{image}@{digest}"),
            ReleaseSource::Image { image, digest: None } => image.clone(),
            ReleaseSource::Source => local_image(&app.id, &release.id),
        };
        let service = spec.routed_service().ok_or_else(|| fail("the spec has no routed service"))?;
        let stored = self.store.secret_values(app.id.clone()).await?;
        let lookup = |name: &String| {
            stored
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| (name.clone(), v.clone()))
                .ok_or_else(|| fail(format!("secret {name} is not set")))
        };
        let secrets = service.secrets.iter().map(lookup).collect::<Result<Vec<_>, _>>()?;
        let secret_env = service.secret_env.iter().map(lookup).collect::<Result<Vec<_>, _>>()?;
        // What doesn't shape the container is left out, so changing it alone
        // doesn't redeploy.
        let mut shaping = spec.clone();
        shaping.showcase = false;
        for service in &mut shaping.services {
            service.snapshot_exclude.clear();
        }
        let fingerprint = json!({
            "spec": shaping,
            "release": release,
            "image": image,
            "secrets": secrets.iter().map(|(n, v)| (n.clone(), digest_hex(v.as_bytes()))).collect::<Vec<_>>(),
            "secret_env": secret_env.iter().map(|(n, v)| (n.clone(), digest_hex(v.as_bytes()))).collect::<Vec<_>>(),
            "limits": [self.settings.memory_bytes, self.settings.nano_cpus, self.settings.pids_limit],
            "static_image": self.settings.static_image,
        });
        let mut hasher = Sha256::new();
        hasher.update(fingerprint.to_string().as_bytes());
        let health_path = match (&spec.health, kind) {
            (Some(health), _) => Some(health.path.clone()),
            (None, RuntimeKind::Static) => Some("/".to_string()),
            (None, RuntimeKind::Container) => None,
        };
        Ok(Plan {
            app_id: app.id.clone(),
            revision: app.current_revision,
            health_timeout: spec.health_timeout(),
            spec,
            release,
            kind,
            image,
            key: hasher.finish_hex(),
            secrets,
            secret_env,
            health_path,
        })
    }

    pub(crate) fn container_spec(&self, plan: &Plan, secrets_dir: Option<&PathBuf>) -> Result<ContainerSpec, ExecutionError> {
        let service = plan.spec.routed_service().expect("validated");
        let mut labels = BTreeMap::new();
        labels.insert(LABEL_MANAGED.to_string(), "true".to_string());
        labels.insert(LABEL_APP.to_string(), plan.app_id.clone());
        labels.insert(LABEL_ROLE.to_string(), "app".to_string());
        labels.insert(LABEL_SERVICE.to_string(), service.name.clone());
        labels.insert(LABEL_REVISION.to_string(), plan.revision.to_string());
        labels.insert(LABEL_RELEASE.to_string(), plan.release.id.clone());
        labels.insert(LABEL_CONFIG.to_string(), plan.key.clone());
        let limits = &service.limits;
        let tmp_bytes = u64::from(limits.tmp_mb.unwrap_or(64)) << 20;
        let mut tmpfs = BTreeMap::new();
        tmpfs.insert("/tmp".to_string(), format!("rw,noexec,nosuid,size={tmp_bytes},mode=1777"));

        let docker_path = |path: PathBuf| self.layout.docker_path(&path).map_err(fail);
        let (entrypoint, env, binds) = match plan.kind {
            RuntimeKind::Static => {
                let site = docker_path(self.layout.static_site(&plan.app_id, &plan.release.id))?;
                (
                    Some(vec!["/usr/local/bin/dendrophylax".to_string(), "serve-static".to_string()]),
                    vec![
                        "ADDR=0.0.0.0:8080".to_string(),
                        "SITE_ROOT=/site".to_string(),
                        "HOME=/tmp".to_string(),
                        "TMPDIR=/tmp".to_string(),
                    ],
                    vec![format!("{}:/site:ro", site.display())],
                )
            }
            RuntimeKind::Container => {
                let mut env: Vec<String> = service.env.iter().map(|v| format!("{}={}", v.name, v.value)).collect();
                for (name, _) in &plan.secrets {
                    env.push(format!("{name}_FILE={SECRETS_MOUNT}/{}", name.to_ascii_lowercase()));
                }
                for (name, value) in &plan.secret_env {
                    env.push(format!("{name}={value}"));
                }
                env.push(format!("DENDROPHYLAX_APP_ID={}", plan.app_id));
                env.push(format!("DENDROPHYLAX_REVISION={}", plan.revision));
                env.push(format!("DENDROPHYLAX_RELEASE_ID={}", plan.release.id));
                env.push(format!(
                    "DENDROPHYLAX_RELEASE_VERSION={}",
                    plan.release.version.clone().unwrap_or_default()
                ));
                if let Some(domain) = plan.spec.primary_domain() {
                    env.push(format!("DENDROPHYLAX_PRIMARY_DOMAIN={domain}"));
                }
                let data = docker_path(self.layout.data_dir(&plan.app_id))?;
                let persistent = service.persistent_path.as_deref().expect("validated");
                let mut binds = vec![format!("{}:{persistent}", data.display())];
                if let Some(dir) = secrets_dir {
                    binds.push(format!("{}:{SECRETS_MOUNT}:ro", docker_path(dir.clone())?.display()));
                }
                (None, env, binds)
            }
        };
        Ok(ContainerSpec {
            image: plan.image.clone(),
            entrypoint,
            cmd: None,
            env,
            labels,
            network: network_name(&plan.app_id),
            binds,
            tmpfs,
            memory_bytes: limits.memory_mb.map_or(self.settings.memory_bytes, |mb| i64::from(mb) << 20),
            nano_cpus: limits.cpu_percent.map_or(self.settings.nano_cpus, |p| i64::from(p) * 10_000_000),
            pids_limit: self.settings.pids_limit,
            expose_http: true,
        })
    }

    /// Writes the secret files for one container generation (0444 files in a
    /// directory only root can reach on the host, mounted read-only).
    fn write_secrets(&self, plan: &Plan) -> Result<Option<PathBuf>, ExecutionError> {
        if plan.secrets.is_empty() {
            return Ok(None);
        }
        let dir = self.layout.secrets_dir(&plan.app_id, plan.generation());
        let io = |e: std::io::Error| fail(format!("write secret files: {e}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(io)?;
        fs::set_permissions(self.layout.secrets_root(&plan.app_id), fs::Permissions::from_mode(0o700)).map_err(io)?;
        for (name, value) in &plan.secrets {
            let path = dir.join(name.to_ascii_lowercase());
            fs::write(&path, value).map_err(io)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).map_err(io)?;
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).map_err(io)?;
        Ok(Some(dir))
    }

    /// Removes secret directories of other generations.
    fn prune_secrets(&self, app_id: &str, keep: Option<&str>) {
        let Ok(entries) = fs::read_dir(self.layout.secrets_root(app_id)) else { return };
        for entry in entries.flatten() {
            if Some(entry.file_name().to_string_lossy().as_ref()) != keep {
                let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o700));
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    pub(crate) fn prepare_data_dir(&self, app_id: &str) -> Result<(), ExecutionError> {
        let dir = self.layout.data_dir(app_id);
        let io = |e: std::io::Error| fail(format!("prepare data directory: {e}"));
        fs::create_dir_all(&dir).map_err(io)?;
        fs::set_permissions(self.layout.app_dir(app_id), fs::Permissions::from_mode(0o700)).map_err(io)?;
        // The container's user is unknown; the data directory is only reachable
        // through the 0700 application directory on the host.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).map_err(io)?;
        Ok(())
    }

    /// Makes the plan's image available: present, pulled, or built.
    async fn ensure_image(&self, plan: &Plan, ctx: &JobContext) -> Result<Option<DeploymentRecord>, ExecutionError> {
        if self.docker.inspect_image(&plan.image).await?.is_some() {
            return Ok(None);
        }
        match &plan.release.source {
            ReleaseSource::Static => Err(fail(format!(
                "static image {} is missing; build it with `make static-image`",
                plan.image
            ))),
            ReleaseSource::Image { .. } => {
                ctx.stage("pulling", format!("pulling {}", plan.image)).await;
                let auth = self.registry_auth(&plan.image)?;
                let (tx, forward) = Self::forward_output(ctx, "pulling");
                let pulled = self.docker.pull_image(&plan.image, auth.as_ref(), tx).await;
                let _ = forward.await;
                if let Err(error) = pulled
                    && self.docker.inspect_image(&plan.image).await?.is_none()
                {
                    return Err(failed_with(plan.record("pull", false, error.message)));
                }
                self.store.record_image(plan.image.clone(), Some(plan.app_id.clone())).await?;
                Ok(Some(plan.record("pull", true, format!("pulled {}", plan.image))))
            }
            ReleaseSource::Source => {
                match self.build_source(plan, ctx).await {
                    Ok(()) => {}
                    Err(error) if error.cancelled => return Err(error),
                    Err(error) => return Err(failed_with(plan.record("build", false, error.message))),
                }
                self.store.record_image(plan.image.clone(), Some(plan.app_id.clone())).await?;
                Ok(Some(plan.record("build", true, format!("built {}", plan.image))))
            }
        }
    }

    async fn build_source(&self, plan: &Plan, ctx: &JobContext) -> Result<(), ExecutionError> {
        ctx.stage("extracting", "extracting the source archive").await;
        let zip = self.layout.source_zip(&plan.app_id, &plan.release.id);
        let expected = plan.release.sha256.clone();
        let work = self.layout.builds().join(format!("build-{}", crate::util::token24()));
        let context = {
            let (zip, work) = (zip.clone(), work.clone());
            tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
                let actual = crate::util::sha256::file_hex(&zip).map_err(|e| format!("read source archive: {e}"))?;
                if Some(&actual) != expected.as_ref() {
                    return Err("source archive does not match its recorded sha256".into());
                }
                archive::extract_zip(&zip, &work, archive::Limits::default()).map_err(|e| e.to_string())?;
                archive::find_root(&work, "Dockerfile").map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| fail(format!("extract task failed: {e}")))?
        };
        let context = match context {
            Ok(context) => context,
            Err(message) => {
                let _ = fs::remove_dir_all(&work);
                return Err(fail(message));
            }
        };

        ctx.stage("building", format!("building {}", plan.image)).await;
        let mut labels = BTreeMap::new();
        labels.insert(LABEL_MANAGED.to_string(), "true".to_string());
        labels.insert(LABEL_APP.to_string(), plan.app_id.clone());
        labels.insert(LABEL_RELEASE.to_string(), plan.release.id.clone());
        let (tx, forward) = Self::forward_output(ctx, "building");
        let cancel = ctx.clone();
        let result = self
            .runner
            .run(
                Command::Build { context, tag: plan.image.clone(), labels },
                self.settings.build_timeout,
                tx,
                Box::pin(async move { cancel.cancelled().await }),
            )
            .await;
        let _ = forward.await;
        let _ = fs::remove_dir_all(&work);
        match result {
            Ok(()) => {}
            Err(crate::process::ProcessError::Cancelled) => return Err(ExecutionError::cancelled()),
            Err(error) => return Err(fail(format!("build failed: {error}"))),
        }
        if self.docker.inspect_image(&plan.image).await?.is_none() {
            return Err(fail("the build finished without producing the expected image"));
        }
        Ok(())
    }

    /// Refuses images that declare volumes other than the managed persistent path.
    async fn check_volumes(&self, plan: &Plan) -> Result<(), ExecutionError> {
        let Some(image) = self.docker.inspect_image(&plan.image).await? else {
            return Ok(());
        };
        let persistent = plan
            .spec
            .routed_service()
            .and_then(|s| s.persistent_path.clone())
            .unwrap_or_default();
        assess_volumes(&image.volumes, &persistent)
    }

    async fn deploy(
        &self,
        app: &Application,
        restore: Option<&str>,
        ctx: &JobContext,
    ) -> Result<(DeploymentRecord, Option<String>), ExecutionError> {
        ctx.stage("planning", "resolving release, image and secrets").await;
        let plan = self.plan(app).await?;
        if let Some(paused) = self.paused(&app.id)
            && paused.key == plan.key
            && restore.is_none()
        {
            return Err(failed_with(plan.record(
                "noop",
                false,
                format!(
                    "deployment paused after the previous attempt failed: {}; change the spec or ask for a reconcile to retry",
                    paused.message
                ),
            )));
        }

        ctx.check()?;
        self.ensure_network(&app.id).await?;
        if plan.kind == RuntimeKind::Container {
            self.prepare_data_dir(&app.id)?;
        }
        let image_record = self.ensure_image(&plan, ctx).await?;
        ctx.check()?;
        if plan.kind == RuntimeKind::Container {
            ctx.stage("inspecting", "checking the image's declared volumes").await;
            match self.check_volumes(&plan).await {
                Ok(()) => {}
                Err(error) => {
                    self.pause(&app.id, &plan.key, &error.message);
                    return Err(failed_with(plan.record("deploy", false, error.message)));
                }
            }
        }
        if let Some(record) = &image_record {
            ctx.info(&record.action, record.message.clone()).await;
        }

        let stable = self.docker.inspect_container(&container_name(&app.id)).await?;

        // Rollback: keep the current data, then put the snapshot's data in place.
        let mut safety = None;
        if let Some(snapshot) = restore {
            if let Some(current) = &stable
                && current.running
            {
                ctx.stage("stopping", "stopping the runtime for the data rollback").await;
                self.docker.stop_container(&container_name(&app.id), app.spec.stop_timeout()).await?;
            }
            let revision = stable.as_ref().and_then(revision_label);
            let release = stable.as_ref().and_then(|c| c.labels.get(LABEL_RELEASE).cloned());
            let kept = self.snapshot_data(&app.id, "pre-rollback", revision, release).await?;
            ctx.info("snapshotting", format!("current data kept as {}", kept.id)).await;
            self.restore_data(&app.id, snapshot, ctx).await?;
            safety = Some(kept.id);
        }

        let outcome = match &stable {
            Some(current) if current.labels.get(LABEL_CONFIG) == Some(&plan.key) && current.image == plan.image => {
                self.ensure_started(&plan, current, safety.as_deref(), ctx).await
            }
            None => self.create_initial(&plan, safety.as_deref(), ctx).await,
            Some(current) => self.replace(&plan, current, safety.as_deref(), ctx).await,
        };

        match outcome {
            Ok((mut record, health)) => {
                self.unpause(&app.id);
                self.prune_secrets(&app.id, Some(plan.generation()));
                if let Some(image) = image_record {
                    record.message = format!("{}; {}", image.message, record.message);
                }
                Ok((record, Some(health)))
            }
            Err(error) => {
                if !error.cancelled {
                    self.pause(&app.id, &plan.key, &error.message);
                }
                Err(error)
            }
        }
    }

    /// The running container already has this configuration: start it if
    /// needed and check its health.
    async fn ensure_started(
        &self,
        plan: &Plan,
        current: &ContainerInfo,
        safety: Option<&str>,
        ctx: &JobContext,
    ) -> Result<(DeploymentRecord, String), ExecutionError> {
        let name = container_name(&plan.app_id);
        let mut action = "noop";
        let running = current.running && safety.is_none();
        if !running {
            ctx.stage("starting", "starting the existing runtime").await;
            if let Err(error) = self.docker.start_container(&name).await {
                return Err(self.fail_start(plan, safety, false, "start", error.message, ctx).await);
            }
            action = "start";
        }
        match self.check_health(plan, &name, ctx).await {
            Ok(health) => {
                let mut record = plan.record(action, true, if action == "start" { "runtime started" } else { "already up to date" });
                record.container_id = Some(short_id(&current.id));
                record.snapshot_id = safety.map(str::to_string);
                Ok((record, health))
            }
            Err(message) if action == "noop" => {
                // Still running, just unhealthy: report it without tearing anything down.
                let mut record = plan.record("noop", false, message);
                record.container_id = Some(short_id(&current.id));
                let mut status = self.observe(&plan.app_id, "running", false).await;
                status.health = Some("unhealthy".into());
                self.set_status(status);
                Err(failed_with(record))
            }
            Err(message) => Err(self.fail_start(plan, safety, false, "start", message, ctx).await),
        }
    }

    async fn create_initial(
        &self,
        plan: &Plan,
        safety: Option<&str>,
        ctx: &JobContext,
    ) -> Result<(DeploymentRecord, String), ExecutionError> {
        let name = container_name(&plan.app_id);
        let mut snapshot = safety.map(str::to_string);
        if snapshot.is_none()
            && plan.kind == RuntimeKind::Container
            && fs::read_dir(self.layout.data_dir(&plan.app_id)).is_ok_and(|mut d| d.next().is_some())
        {
            ctx.stage("snapshotting", "snapshotting existing data before the first deploy").await;
            snapshot = Some(self.snapshot_data(&plan.app_id, "pre-deploy", None, None).await?.id);
        }
        let secrets = self.write_secrets(plan)?;
        let spec = self.container_spec(plan, secrets.as_ref())?;
        ctx.stage("starting", "creating the runtime").await;
        if let Err(error) = self.docker.create_container(&name, &spec).await {
            return Err(failed_with(plan.record("deploy", false, error.message)));
        }
        if let Err(error) = self.docker.start_container(&name).await {
            self.docker.remove_container(&name).await?;
            return Err(self.fail_start(plan, snapshot.as_deref(), false, "deploy", error.message, ctx).await);
        }
        match self.check_health(plan, &name, ctx).await {
            Ok(health) => {
                let container = self.docker.inspect_container(&name).await?;
                let mut record = plan.record("deploy", true, "release deployed and health gate passed");
                record.snapshot_id = snapshot;
                record.container_id = container.map(|c| short_id(&c.id));
                Ok((record, health))
            }
            Err(message) => {
                self.capture_logs(&name, ctx).await;
                self.docker.stop_container(&name, 5).await?;
                self.docker.remove_container(&name).await?;
                Err(self.fail_start(plan, snapshot.as_deref(), false, "deploy", message, ctx).await)
            }
        }
    }

    /// Replaces the stable container with a candidate that must pass the
    /// health gate first. Container applications stop the old runtime and
    /// snapshot its data before the candidate starts (one writer at a time);
    /// static sites keep serving until the swap.
    async fn replace(
        &self,
        plan: &Plan,
        previous: &ContainerInfo,
        safety: Option<&str>,
        ctx: &JobContext,
    ) -> Result<(DeploymentRecord, String), ExecutionError> {
        let stable = container_name(&plan.app_id);
        let candidate = candidate_name(&plan.app_id);
        let old = previous_name(&plan.app_id);
        let was_running = previous.running;
        let previous_revision = revision_label(previous);
        let previous_release = previous.labels.get(LABEL_RELEASE).cloned();
        self.docker.remove_container(&candidate).await?;
        self.docker.remove_container(&old).await?;

        let mut snapshot = safety.map(str::to_string);
        if plan.kind == RuntimeKind::Container {
            if was_running && safety.is_none() {
                ctx.stage("stopping", "stopping the current runtime").await;
                self.docker.stop_container(&stable, plan.spec.stop_timeout()).await?;
            }
            if snapshot.is_none() {
                ctx.stage("snapshotting", "snapshotting data before the deploy").await;
                match self
                    .snapshot_data(&plan.app_id, "pre-deploy", previous_revision, previous_release.clone())
                    .await
                {
                    Ok(taken) => snapshot = Some(taken.id),
                    Err(error) => {
                        if was_running {
                            let _ = self.docker.start_container(&stable).await;
                        }
                        return Err(failed_with(plan.record("replace", false, format!("pre-deploy snapshot failed: {}", error.message))));
                    }
                }
            }
        }

        let with_history = |mut record: DeploymentRecord| {
            record.previous_revision = previous_revision;
            record.previous_release_id = previous_release.clone();
            record.snapshot_id = snapshot.clone();
            record
        };
        // Only container applications stopped the old runtime.
        let restart_old = was_running && plan.kind == RuntimeKind::Container;

        let secrets = self.write_secrets(plan)?;
        let spec = self.container_spec(plan, secrets.as_ref())?;
        ctx.stage("starting", "creating the candidate runtime").await;
        if let Err(error) = self.docker.create_container(&candidate, &spec).await {
            let error = self
                .fail_start(plan, safety, restart_old, "replace", format!("create candidate: {}", error.message), ctx)
                .await;
            return Err(with_record(error, &with_history));
        }
        if let Err(error) = self.docker.start_container(&candidate).await {
            self.docker.remove_container(&candidate).await?;
            let error = self
                .fail_start(plan, snapshot.as_deref(), restart_old, "replace", format!("start candidate: {}", error.message), ctx)
                .await;
            return Err(with_record(error, &with_history));
        }
        if let Err(message) = self.check_health(plan, &candidate, ctx).await {
            self.capture_logs(&candidate, ctx).await;
            self.docker.stop_container(&candidate, 5).await?;
            self.docker.remove_container(&candidate).await?;
            let error = self
                .fail_start(
                    plan,
                    snapshot.as_deref(),
                    restart_old,
                    "replace",
                    format!("candidate failed its health gate; previous runtime kept: {message}"),
                    ctx,
                )
                .await;
            return Err(with_record(error, &with_history));
        }

        // Keep the old container until the candidate holds the stable name.
        ctx.stage("promoting", "promoting the healthy candidate").await;
        if let Err(error) = self.docker.rename_container(&stable, &old).await {
            self.docker.stop_container(&candidate, 5).await?;
            self.docker.remove_container(&candidate).await?;
            let error = self
                .fail_start(plan, snapshot.as_deref(), restart_old, "replace", format!("prepare hand-off: {}", error.message), ctx)
                .await;
            return Err(with_record(error, &with_history));
        }
        if let Err(error) = self.docker.rename_container(&candidate, &stable).await {
            self.docker.stop_container(&candidate, 5).await?;
            self.docker.remove_container(&candidate).await?;
            self.docker.rename_container(&old, &stable).await?;
            let error = self
                .fail_start(plan, snapshot.as_deref(), restart_old, "replace", format!("activate candidate: {}", error.message), ctx)
                .await;
            return Err(with_record(error, &with_history));
        }
        self.docker.stop_container(&old, 5).await?;
        self.docker.remove_container(&old).await?;

        let promoted = self.docker.inspect_container(&stable).await?;
        let mut record = with_history(plan.record("replace", true, "candidate passed its health gate and replaced the previous runtime"));
        record.container_id = promoted.map(|c| short_id(&c.id));
        let health = if plan.health_path.is_some() { "healthy" } else { "disabled" };
        Ok((record, health.to_string()))
    }

    /// Undoes a failed start: restores the data snapshot (container apps),
    /// restarts the previous runtime if it was running, and builds the error.
    async fn fail_start(
        &self,
        plan: &Plan,
        snapshot: Option<&str>,
        restart_previous: bool,
        action: &str,
        message: String,
        ctx: &JobContext,
    ) -> ExecutionError {
        let mut message = message;
        if plan.kind == RuntimeKind::Container
            && let Some(snapshot) = snapshot
        {
            ctx.stage("restoring", format!("restoring data from {snapshot}")).await;
            if let Err(error) = self.restore_data(&plan.app_id, snapshot, ctx).await {
                message = format!("{message}; restore {snapshot}: {}", error.message);
            } else {
                message = format!("{message}; data restored from {snapshot}");
            }
        }
        if restart_previous {
            ctx.stage("starting", "restarting the previous runtime").await;
            if let Err(error) = self.docker.start_container(&container_name(&plan.app_id)).await {
                message = format!("{message}; restart previous runtime: {}", error.message);
            }
        }
        let mut record = plan.record(action, false, message);
        record.snapshot_id = snapshot.map(str::to_string);
        failed_with(record)
    }

    /// Probes the health path, or (without one) checks the container stayed up.
    async fn check_health(&self, plan: &Plan, target: &str, ctx: &JobContext) -> Result<String, String> {
        match &plan.health_path {
            Some(path) => {
                self.probe(Some(ctx), &plan.app_id, target, path, plan.health_timeout).await?;
                Ok("healthy".into())
            }
            None => {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                match self.docker.inspect_container(target).await {
                    Ok(Some(container)) if container.running => Ok("disabled".into()),
                    Ok(Some(container)) => Err(format!("runtime exited with code {}", container.exit_code)),
                    Ok(None) => Err("runtime disappeared after starting".into()),
                    Err(error) => Err(error.message),
                }
            }
        }
    }

    async fn capture_logs(&self, name: &str, ctx: &JobContext) {
        if let Ok(logs) = self.docker.logs(name, 200).await {
            let logs = strip_timestamps(&logs);
            if !logs.trim().is_empty() {
                ctx.error("candidate_logs", logs).await;
            }
        }
    }
}

fn with_record(error: ExecutionError, decorate: &dyn Fn(DeploymentRecord) -> DeploymentRecord) -> ExecutionError {
    let mut result = error.result.clone().map(|r| *r).unwrap_or_default();
    if let Some(record) = result.deployment.take() {
        result.deployment = Some(decorate(record));
    }
    ExecutionError::new(error.message).with_result(result)
}

fn revision_label(container: &ContainerInfo) -> Option<i64> {
    container.labels.get(LABEL_REVISION).and_then(|r| r.parse().ok())
}

/// Images may declare `VOLUME`s only at the managed persistent path: anything
/// else would silently create anonymous volumes Dendrophylax does not manage.
pub(crate) fn assess_volumes(volumes: &[String], persistent: &str) -> Result<(), ExecutionError> {
    let mut declared: Vec<String> = volumes
        .iter()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| v.starts_with('/'))
        .collect();
    declared.sort();
    if declared.is_empty() {
        return Ok(());
    }
    let unmanaged: Vec<&String> = declared.iter().filter(|v| v.as_str() != persistent).collect();
    if !declared.iter().any(|v| v == persistent) {
        return Err(fail(format!(
            "the image declares volume(s) {}, but the persistent path is {persistent}; set persistent_path to the image's volume (and move existing data into the managed data directory first)",
            declared.join(", ")
        )));
    }
    if !unmanaged.is_empty() {
        return Err(fail(format!(
            "the image declares unmanaged volume(s) {}; only one persistent path ({persistent}) is managed",
            unmanaged.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumes() {
        assert!(assess_volumes(&[], "/data").is_ok());
        assert!(assess_volumes(&["/data".into()], "/data").is_ok());
        assert!(assess_volumes(&["/var/lib/db".into()], "/data").is_err());
        assert!(assess_volumes(&["/data".into(), "/cache".into()], "/data").is_err());
    }
}
