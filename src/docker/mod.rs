//! Containers through the Docker Engine API. The runtime uses the [`Docker`]
//! trait; [`client::EngineClient`] talks to the daemon and [`fake::FakeDocker`]
//! stands in for it in tests.

pub mod client;
pub mod fake;

use std::{collections::BTreeMap, future::Future, pin::Pin};

use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::mpsc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The Engine API version Dendrophylax speaks (Docker 25 and later).
pub const API_VERSION: &str = "1.44";

#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("{message}")]
pub struct DockerError {
    /// The HTTP status from the daemon, when there was one.
    pub status: Option<u16>,
    pub message: String,
}

impl DockerError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            status: None,
            message: message.into(),
        }
    }

    pub fn status(status: u16, message: impl Into<String>) -> Self {
        Self {
            status: Some(status),
            message: message.into(),
        }
    }

    pub fn is_not_found(&self) -> bool {
        self.status == Some(404)
    }
}

pub type DockerResult<T> = Result<T, DockerError>;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VersionInfo {
    pub version: String,
    pub api_version: String,
    pub min_api_version: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ContainerInfo {
    pub id: String,
    pub name: String,
    pub image: String,
    pub labels: BTreeMap<String, String>,
    pub status: String,
    pub running: bool,
    pub started_at: String,
    pub restart_count: i64,
    pub exit_code: i64,
    pub error: String,
    pub health: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ContainerSummary {
    pub id: String,
    pub names: Vec<String>,
    pub image: String,
    pub labels: BTreeMap<String, String>,
}

impl ContainerSummary {
    pub fn has_name(&self, name: &str) -> bool {
        self.names.iter().any(|n| n.trim_start_matches('/') == name)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ImageInfo {
    pub id: String,
    /// Paths the image declares with `VOLUME`.
    pub volumes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NetworkInfo {
    pub id: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    /// Names of attached containers.
    pub containers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryAuth {
    pub username: String,
    pub password: String,
    pub server: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Stats {
    pub memory_bytes: u64,
    pub cpu_percent: f64,
}

/// One message from the daemon's `/events` stream.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DockerEvent {
    /// `container`, `image`, `network`, ...
    pub kind: String,
    /// `start`, `die`, `health_status: healthy`, ...
    pub action: String,
    pub id: String,
    pub attributes: BTreeMap<String, String>,
}

/// What Dendrophylax asks Docker to create. Every container is locked down the
/// same way: read-only root, no capabilities, no new privileges, resource caps.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ContainerSpec {
    pub image: String,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub env: Vec<String>,
    pub labels: BTreeMap<String, String>,
    pub network: String,
    pub binds: Vec<String>,
    pub tmpfs: BTreeMap<String, String>,
    pub memory_bytes: i64,
    pub nano_cpus: i64,
    pub pids_limit: i64,
    /// Expose 8080/tcp (routed services).
    pub expose_http: bool,
}

impl ContainerSpec {
    pub fn to_engine_json(&self) -> Value {
        let mut body = json!({
            "Image": self.image,
            "Env": self.env,
            "Labels": self.labels,
            "HostConfig": {
                "NetworkMode": self.network,
                "Binds": self.binds,
                "ReadonlyRootfs": true,
                "CapDrop": ["ALL"],
                "SecurityOpt": ["no-new-privileges:true"],
                "Memory": self.memory_bytes,
                "NanoCpus": self.nano_cpus,
                "PidsLimit": self.pids_limit,
                "Tmpfs": self.tmpfs,
                "RestartPolicy": { "Name": "no", "MaximumRetryCount": 0 },
                "LogConfig": { "Type": "json-file", "Config": { "max-size": "10m", "max-file": "3" } },
            },
        });
        if let Some(entrypoint) = &self.entrypoint {
            body["Entrypoint"] = json!(entrypoint);
        }
        if let Some(cmd) = &self.cmd {
            body["Cmd"] = json!(cmd);
        }
        if self.expose_http {
            body["ExposedPorts"] = json!({ "8080/tcp": {} });
        }
        body
    }
}

/// The Docker operations Dendrophylax uses.
pub trait Docker: Send + Sync + 'static {
    fn version(&self) -> BoxFuture<'_, DockerResult<VersionInfo>>;

    fn inspect_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<Option<ContainerInfo>>>;
    /// Containers (running or not) carrying `label` (`key=value` or `key`).
    fn list_containers<'a>(&'a self, label: &'a str) -> BoxFuture<'a, DockerResult<Vec<ContainerSummary>>>;
    fn create_container<'a>(&'a self, name: &'a str, spec: &'a ContainerSpec) -> BoxFuture<'a, DockerResult<String>>;
    fn start_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<()>>;
    /// Stops a container; succeeds if it is already stopped or gone.
    fn stop_container<'a>(&'a self, name: &'a str, timeout_secs: u32) -> BoxFuture<'a, DockerResult<()>>;
    fn restart_container<'a>(&'a self, name: &'a str, timeout_secs: u32) -> BoxFuture<'a, DockerResult<()>>;
    /// Removes a container; succeeds if it is already gone.
    fn remove_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<()>>;
    fn rename_container<'a>(&'a self, name: &'a str, new_name: &'a str) -> BoxFuture<'a, DockerResult<()>>;
    /// Waits for a container to stop and returns its exit code.
    fn wait_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<i64>>;
    fn logs<'a>(&'a self, name: &'a str, tail: usize) -> BoxFuture<'a, DockerResult<String>>;
    fn stats<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<Stats>>;

    fn inspect_image<'a>(&'a self, reference: &'a str) -> BoxFuture<'a, DockerResult<Option<ImageInfo>>>;
    /// Pulls an image, sending progress lines to `progress`.
    fn pull_image<'a>(
        &'a self,
        reference: &'a str,
        auth: Option<&'a RegistryAuth>,
        progress: mpsc::UnboundedSender<String>,
    ) -> BoxFuture<'a, DockerResult<()>>;
    /// Removes an image; `Ok(false)` when Docker refuses because it is in use.
    fn remove_image<'a>(&'a self, reference: &'a str) -> BoxFuture<'a, DockerResult<bool>>;

    fn inspect_network<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<Option<NetworkInfo>>>;
    fn list_networks<'a>(&'a self, label: &'a str) -> BoxFuture<'a, DockerResult<Vec<NetworkInfo>>>;
    fn create_network<'a>(
        &'a self,
        name: &'a str,
        labels: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, DockerResult<()>>;
    /// Attaches a container, which the others there also find by `aliases`.
    fn connect_network<'a>(
        &'a self,
        network: &'a str,
        container: &'a str,
        aliases: &'a [&'a str],
    ) -> BoxFuture<'a, DockerResult<()>>;
    fn disconnect_network<'a>(&'a self, network: &'a str, container: &'a str) -> BoxFuture<'a, DockerResult<()>>;
    /// Removes a network; succeeds if it is already gone.
    fn remove_network<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<()>>;

    /// Streams events matching `label` into `sink` until the stream ends or
    /// the receiver is dropped.
    fn events<'a>(&'a self, label: &'a str, sink: mpsc::Sender<DockerEvent>) -> BoxFuture<'a, DockerResult<()>>;
}

/// Splits Docker's multiplexed log stream (8-byte frame headers) into text.
/// Input without frame headers (a TTY container) is returned as-is.
pub fn demux_logs(mut data: &[u8]) -> String {
    let original = data;
    let mut out = Vec::with_capacity(data.len());
    while data.len() >= 8 {
        let stream = data[0];
        if stream > 2 || data[1] != 0 || data[2] != 0 || data[3] != 0 {
            return String::from_utf8_lossy(original).into_owned();
        }
        let size = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
        if data.len() < 8 + size {
            return String::from_utf8_lossy(original).into_owned();
        }
        out.extend_from_slice(&data[8..8 + size]);
        data = &data[8 + size..];
    }
    if out.is_empty() {
        return String::from_utf8_lossy(original).into_owned();
    }
    out.extend_from_slice(data);
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(stream: u8, text: &str) -> Vec<u8> {
        let mut out = vec![stream, 0, 0, 0];
        out.extend_from_slice(&(text.len() as u32).to_be_bytes());
        out.extend_from_slice(text.as_bytes());
        out
    }

    #[test]
    fn demultiplexes_stdout_and_stderr() {
        let mut data = frame(1, "hello\n");
        data.extend(frame(2, "oops\n"));
        assert_eq!(demux_logs(&data), "hello\noops\n");
    }

    #[test]
    fn passes_through_tty_output() {
        assert_eq!(demux_logs(b"plain text output\n"), "plain text output\n");
    }

    #[test]
    fn container_spec_is_locked_down() {
        let spec = ContainerSpec {
            image: "x".into(),
            network: "n".into(),
            expose_http: true,
            ..ContainerSpec::default()
        };
        let json = spec.to_engine_json();
        assert_eq!(json["HostConfig"]["ReadonlyRootfs"], true);
        assert_eq!(json["HostConfig"]["CapDrop"][0], "ALL");
        assert_eq!(json["HostConfig"]["RestartPolicy"]["Name"], "no");
        assert!(json["ExposedPorts"]["8080/tcp"].is_object());
        assert!(json.get("Cmd").is_none());
    }
}
