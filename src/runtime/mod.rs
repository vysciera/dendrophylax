//! The host runtime: makes Docker and Caddy match the stored specs, one
//! application at a time, and runs the one-off commands.

mod cleanup;
mod deploy;
mod events;
mod executor;
mod ops;
mod routes;

pub use executor::HostExecutor;

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    caddy::{CaddyAdmin, ManagementRoute},
    config::Config,
    docker::{ContainerInfo, ContainerSpec, Docker, DockerError, RegistryAuth, VersionInfo, API_VERSION},
    domain::status::RuntimeStatus,
    layout::Layout,
    process::Runner,
    storage::Store,
    util::now_ms,
    worker::{ExecutionError, JobContext},
};

/// The label every Dendrophylax-managed Docker object carries.
pub const MANAGED_LABEL: &str = "io.dendrophylax.managed=true";
pub const LABEL_MANAGED: &str = "io.dendrophylax.managed";
pub const LABEL_APP: &str = "io.dendrophylax.app";
pub const LABEL_ROLE: &str = "io.dendrophylax.role";
pub const LABEL_SERVICE: &str = "io.dendrophylax.service";
pub const LABEL_REVISION: &str = "io.dendrophylax.revision";
pub const LABEL_RELEASE: &str = "io.dendrophylax.release";
pub const LABEL_CONFIG: &str = "io.dendrophylax.config";
pub const LABEL_EPHEMERAL: &str = "io.dendrophylax.ephemeral";

/// Where application secrets appear inside containers.
pub const SECRETS_MOUNT: &str = "/run/secrets";

fn hex(app_id: &str) -> &str {
    app_id.trim_start_matches("app_")
}

pub fn container_name(app_id: &str) -> String {
    format!("dendrophylax-{}", hex(app_id))
}

pub fn candidate_name(app_id: &str) -> String {
    format!("{}-candidate", container_name(app_id))
}

pub fn previous_name(app_id: &str) -> String {
    format!("{}-previous", container_name(app_id))
}

pub fn network_name(app_id: &str) -> String {
    format!("dphnet-{}", hex(app_id))
}

/// The tag for an image built from a source release.
pub fn local_image(app_id: &str, release_id: &str) -> String {
    format!("dendrophylax.local/{}:{}", hex(app_id), release_id.trim_start_matches("rel_"))
}

/// The parts of the configuration the runtime uses.
#[derive(Debug, Clone)]
pub struct Settings {
    pub static_image: String,
    pub caddy_container: String,
    pub memory_bytes: i64,
    pub nano_cpus: i64,
    pub pids_limit: i64,
    pub snapshot_retention: usize,
    pub revision_retention: usize,
    pub release_grace: Duration,
    pub build_timeout: Duration,
    pub management: ManagementRoute,
    pub caddyfile_path: PathBuf,
    pub managed_routes_path: PathBuf,
    pub ghcr_username: Option<String>,
    pub ghcr_token_file: Option<PathBuf>,
}

impl Settings {
    pub fn from_config(config: &Config) -> Self {
        Self {
            static_image: config.static_image.clone(),
            caddy_container: config.caddy_container.clone(),
            memory_bytes: config.memory_bytes,
            nano_cpus: config.nano_cpus,
            pids_limit: config.pids_limit,
            snapshot_retention: config.snapshot_retention,
            revision_retention: config.revision_retention,
            release_grace: config.release_grace,
            build_timeout: config.build_timeout,
            management: ManagementRoute {
                hostname: config.management_hostname.clone(),
                upstream: config.management_upstream.clone(),
                health_path: config.management_health_path.clone(),
            },
            caddyfile_path: config.caddyfile_path(),
            managed_routes_path: config.managed_routes_path(),
            ghcr_username: config.ghcr_username.clone(),
            ghcr_token_file: config.ghcr_token_file.clone(),
        }
    }
}

/// A deployment that failed. The same revision and configuration is not
/// retried automatically until a new spec, an explicit reconcile, or a restart.
#[derive(Debug, Clone)]
struct Paused {
    key: String,
    message: String,
}

pub struct Runtime {
    pub(crate) store: Arc<Store>,
    pub(crate) docker: Arc<dyn Docker>,
    pub(crate) runner: Arc<dyn Runner>,
    pub(crate) caddy: Arc<dyn CaddyAdmin>,
    pub(crate) layout: Layout,
    pub settings: Settings,
    statuses: RwLock<HashMap<String, RuntimeStatus>>,
    paused: Mutex<HashMap<String, Paused>>,
    routes: tokio::sync::Mutex<bool>,
    docker_version: Mutex<Option<VersionInfo>>,
    last_cleanup: AtomicI64,
}

impl From<DockerError> for ExecutionError {
    fn from(error: DockerError) -> Self {
        ExecutionError::new(error.message)
    }
}

pub(crate) fn fail(message: impl Into<String>) -> ExecutionError {
    ExecutionError::new(message)
}

impl Runtime {
    pub fn new(
        store: Arc<Store>,
        docker: Arc<dyn Docker>,
        runner: Arc<dyn Runner>,
        caddy: Arc<dyn CaddyAdmin>,
        layout: Layout,
        settings: Settings,
    ) -> Self {
        Self {
            store,
            docker,
            runner,
            caddy,
            layout,
            settings,
            statuses: RwLock::new(HashMap::new()),
            paused: Mutex::new(HashMap::new()),
            routes: tokio::sync::Mutex::new(false),
            docker_version: Mutex::new(None),
            last_cleanup: AtomicI64::new(0),
        }
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Checks that Docker speaks the pinned API version, and prepares the data root.
    pub async fn connect(&self) -> Result<VersionInfo, String> {
        self.layout.create_dirs().map_err(|e| format!("prepare data root: {e}"))?;
        let version = self.docker.version().await.map_err(|e| e.to_string())?;
        if !api_at_least(&version.api_version, API_VERSION)
            || (!version.min_api_version.is_empty() && !api_at_least(API_VERSION, &version.min_api_version))
        {
            return Err(format!(
                "docker {} speaks API {}..{}; dendrophylax needs {API_VERSION}",
                version.version, version.min_api_version, version.api_version
            ));
        }
        match self.docker.inspect_image(&self.settings.static_image).await {
            Ok(Some(_)) => {}
            Ok(None) => tracing::warn!(
                image = %self.settings.static_image,
                "static image is missing; static sites and health probes will fail until it is built"
            ),
            Err(error) => tracing::warn!(%error, "could not inspect the static image"),
        }
        *self.docker_version.lock().unwrap() = Some(version.clone());
        Ok(version)
    }

    /// Health for `/v1/status`.
    pub async fn health(&self) -> Value {
        let version = self.docker_version.lock().unwrap().clone();
        let applications = self.store.list_applications().await.map(|a| a.len()).ok();
        let last_cleanup = self.last_cleanup.load(Ordering::Relaxed);
        json!({
            "docker": version.as_ref().map(|v| json!({"version": v.version, "api": v.api_version, "pinned_api": API_VERSION})),
            "error": if version.is_none() { Some("docker API has not been negotiated") } else { None },
            "applications": applications,
            "registries": if self.settings.ghcr_username.is_some() { vec!["ghcr.io"] } else { vec![] },
            "last_cleanup_at": (last_cleanup > 0).then_some(last_cleanup),
        })
    }

    pub fn cached_status(&self, app_id: &str) -> Option<RuntimeStatus> {
        self.statuses.read().unwrap().get(app_id).cloned()
    }

    pub(crate) fn set_status(&self, status: RuntimeStatus) {
        self.statuses.write().unwrap().insert(status.app_id.clone(), status);
    }

    pub(crate) fn forget_status(&self, app_id: &str) {
        self.statuses.write().unwrap().remove(app_id);
    }

    pub(crate) fn statuses(&self) -> HashMap<String, RuntimeStatus> {
        self.statuses.read().unwrap().clone()
    }

    fn paused(&self, app_id: &str) -> Option<Paused> {
        self.paused.lock().unwrap().get(app_id).cloned()
    }

    fn pause(&self, app_id: &str, key: &str, message: &str) {
        self.paused.lock().unwrap().insert(
            app_id.to_string(),
            Paused {
                key: key.to_string(),
                message: message.to_string(),
            },
        );
    }

    fn unpause(&self, app_id: &str) {
        self.paused.lock().unwrap().remove(app_id);
    }

    /// Reads a container's state into a status.
    pub(crate) fn status_from(&self, app_id: &str, desired: &str, container: &ContainerInfo) -> RuntimeStatus {
        let mut status = RuntimeStatus::new(app_id, desired, &container.status);
        status.container_id = Some(short_id(&container.id));
        status.image = Some(container.image.clone());
        status.release_id = container.labels.get(LABEL_RELEASE).cloned();
        status.revision = container.labels.get(LABEL_REVISION).and_then(|r| r.parse().ok());
        status.restart_count = container.restart_count;
        status.health = container.health.clone();
        if container.running {
            status.started_at = Some(container.started_at.clone());
        } else if container.status == "exited" {
            status.error = Some(format!("exited with code {}", container.exit_code));
        }
        if !container.error.is_empty() {
            status.error = Some(container.error.clone());
        }
        status
    }

    /// The registry credential for an image, if one is configured.
    pub(crate) fn registry_auth(&self, image: &str) -> Result<Option<RegistryAuth>, ExecutionError> {
        let Some(username) = &self.settings.ghcr_username else {
            return Ok(None);
        };
        if !image.to_ascii_lowercase().starts_with("ghcr.io/") {
            return Ok(None);
        }
        let file = self
            .settings
            .ghcr_token_file
            .as_ref()
            .ok_or_else(|| fail("GHCR token file is not configured"))?;
        let token = std::fs::read_to_string(file).map_err(|e| fail(format!("read GHCR credential: {e}")))?;
        let token = token.trim();
        if token.is_empty() {
            return Err(fail("GHCR credential file is empty"));
        }
        Ok(Some(RegistryAuth {
            username: username.clone(),
            password: token.to_string(),
            server: "ghcr.io".into(),
        }))
    }

    /// Ensures the application's network exists and Caddy is attached to it.
    /// Caddy answers there to the management hostname, so an application can
    /// ask Cypress what is showcased without leaving the host: not every
    /// router lets a host reach its own public address.
    pub(crate) async fn ensure_network(&self, app_id: &str) -> Result<String, ExecutionError> {
        let name = network_name(app_id);
        let network = match self.docker.inspect_network(&name).await? {
            Some(network) => network,
            None => {
                let mut labels = BTreeMap::new();
                labels.insert(LABEL_MANAGED.to_string(), "true".to_string());
                labels.insert(LABEL_APP.to_string(), app_id.to_string());
                self.docker.create_network(&name, &labels).await?;
                self.docker
                    .inspect_network(&name)
                    .await?
                    .ok_or_else(|| fail(format!("network {name} vanished after creation")))?
            }
        };
        let caddy = &self.settings.caddy_container;
        if !network.containers.iter().any(|c| c == caddy) {
            self.docker
                .connect_network(&name, caddy, &[self.settings.management.hostname.as_str()])
                .await
                .map_err(|e| fail(format!("connect Caddy to {name}: {e}")))?;
        }
        Ok(name)
    }

    /// Runs a one-shot probe container on the application's network that polls
    /// `http://<target>:8080<path>` until it answers 2xx/3xx or times out.
    pub(crate) async fn probe(
        &self,
        ctx: Option<&JobContext>,
        app_id: &str,
        target: &str,
        path: &str,
        timeout_secs: u32,
    ) -> Result<(), String> {
        let timeout_secs = timeout_secs.clamp(2, 120);
        let name = format!("dphprobe-{}-{}", hex(app_id), crate::util::token24());
        let mut labels = BTreeMap::new();
        labels.insert(LABEL_MANAGED.to_string(), "true".to_string());
        labels.insert(LABEL_APP.to_string(), app_id.to_string());
        labels.insert(LABEL_ROLE.to_string(), "probe".to_string());
        labels.insert(LABEL_EPHEMERAL.to_string(), "true".to_string());
        let mut tmpfs = BTreeMap::new();
        tmpfs.insert("/tmp".to_string(), "rw,noexec,nosuid,size=8388608,mode=1777".to_string());
        let spec = ContainerSpec {
            image: self.settings.static_image.clone(),
            entrypoint: Some(vec!["/usr/local/bin/dendrophylax".into(), "probe".into()]),
            cmd: Some(vec![format!("http://{target}:8080{path}"), timeout_secs.to_string()]),
            env: vec![],
            labels,
            network: network_name(app_id),
            binds: vec![],
            tmpfs,
            memory_bytes: 32 * 1024 * 1024,
            nano_cpus: 100_000_000,
            pids_limit: 32,
            expose_http: false,
        };
        if let Some(ctx) = ctx {
            ctx.stage("probing", format!("checking health at {path}")).await;
        }
        let result = async {
            self.docker.create_container(&name, &spec).await.map_err(|e| format!("create health probe: {e}"))?;
            self.docker.start_container(&name).await.map_err(|e| format!("start health probe: {e}"))?;
            let wait = Duration::from_secs(u64::from(timeout_secs) + 15);
            let code = tokio::time::timeout(wait, self.docker.wait_container(&name))
                .await
                .map_err(|_| "health probe timed out".to_string())?
                .map_err(|e| format!("health probe failed: {e}"))?;
            if code == 0 {
                Ok(())
            } else {
                let logs = self.docker.logs(&name, 20).await.unwrap_or_default();
                let logs = strip_timestamps(&logs);
                Err(if logs.trim().is_empty() {
                    format!("health check failed: probe exited {code}")
                } else {
                    format!("health check failed: {}", logs.trim())
                })
            }
        }
        .await;
        let _ = self.docker.remove_container(&name).await;
        result
    }

    /// Forwards command output lines to the job's event history.
    pub(crate) fn forward_output(ctx: &JobContext, stage: &'static str) -> (mpsc::UnboundedSender<String>, tokio::task::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let ctx = ctx.clone();
        let handle = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                ctx.output(stage, line).await;
            }
        });
        (tx, handle)
    }

    pub(crate) fn mark_cleanup(&self) {
        self.last_cleanup.store(now_ms(), Ordering::Relaxed);
    }
}

pub(crate) fn short_id(id: &str) -> String {
    id.chars().take(12).collect()
}

/// Removes the RFC 3339 timestamps `docker logs --timestamps` prefixes.
pub(crate) fn strip_timestamps(logs: &str) -> String {
    logs.lines()
        .map(|line| match line.split_once(' ') {
            Some((stamp, rest)) if stamp.len() > 20 && stamp.as_bytes().get(4) == Some(&b'-') && stamp.contains('T') => rest,
            _ => line,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Compares `major.minor` API versions.
fn api_at_least(have: &str, need: &str) -> bool {
    let parse = |v: &str| -> (u32, u32) {
        let mut parts = v.split('.').map(|p| p.parse().unwrap_or(0));
        (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
    };
    parse(have) >= parse(need)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let app = "app_0123456789abcdef01234567";
        assert_eq!(container_name(app), "dendrophylax-0123456789abcdef01234567");
        assert_eq!(network_name(app), "dphnet-0123456789abcdef01234567");
        assert_eq!(
            local_image(app, "rel_aaaaaaaaaaaaaaaaaaaaaaaa"),
            "dendrophylax.local/0123456789abcdef01234567:aaaaaaaaaaaaaaaaaaaaaaaa"
        );
    }

    #[test]
    fn api_versions() {
        assert!(api_at_least("1.47", "1.44"));
        assert!(api_at_least("1.44", "1.44"));
        assert!(!api_at_least("1.43", "1.44"));
        assert!(api_at_least("1.44", "1.24"));
    }

    #[test]
    fn timestamps_are_stripped() {
        assert_eq!(
            strip_timestamps("2026-12-11T10:00:00.123456789Z health endpoint returned HTTP 500\nplain"),
            "health endpoint returned HTTP 500\nplain"
        );
    }
}
