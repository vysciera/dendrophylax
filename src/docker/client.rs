//! The Engine API over `/var/run/docker.sock`, with the API version pinned.

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use base64::Engine as _;
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::unixhttp::{Body, LineReader, UnixHttp, UnixHttpError, read_limited};

use super::{
    API_VERSION, BoxFuture, ContainerInfo, ContainerSpec, ContainerSummary, Docker, DockerError,
    DockerEvent, DockerResult, ImageInfo, NetworkInfo, RegistryAuth, Stats, VersionInfo, demux_logs,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(45);
const PULL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_RESPONSE: usize = 32 << 20;

pub struct EngineClient {
    http: UnixHttp,
}

impl EngineClient {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            http: UnixHttp::new(socket, "docker"),
        }
    }

    fn path(endpoint: &str) -> String {
        format!("/v{API_VERSION}{endpoint}")
    }

    async fn call(
        &self,
        method: Method,
        endpoint: String,
        body: Body,
        timeout: Duration,
    ) -> DockerResult<(StatusCode, bytes::Bytes)> {
        let response = self
            .http
            .request(method, &Self::path(&endpoint), &[], body, timeout, MAX_RESPONSE)
            .await
            .map_err(transport_error)?;
        if response.status.is_success() || response.status == StatusCode::NOT_MODIFIED {
            Ok((response.status, response.body))
        } else {
            Err(api_error(response.status, &response.body))
        }
    }

    async fn call_json<T: for<'de> Deserialize<'de>>(&self, method: Method, endpoint: String, body: Body) -> DockerResult<T> {
        let (_, bytes) = self.call(method, endpoint.clone(), body, DEFAULT_TIMEOUT).await?;
        serde_json::from_slice(&bytes).map_err(|e| DockerError::new(format!("decode {endpoint}: {e}")))
    }

    async fn call_empty(&self, method: Method, endpoint: String, body: Body) -> DockerResult<()> {
        self.call(method, endpoint, body, DEFAULT_TIMEOUT).await.map(|_| ())
    }
}

fn transport_error(error: UnixHttpError) -> DockerError {
    DockerError::new(format!("docker API: {error}"))
}

fn api_error(status: StatusCode, body: &[u8]) -> DockerError {
    #[derive(Deserialize)]
    struct Message {
        message: String,
    }
    let message = serde_json::from_slice::<Message>(body)
        .map(|m| m.message)
        .unwrap_or_else(|_| String::from_utf8_lossy(body).trim().to_string());
    let message = if message.is_empty() {
        format!("docker API returned HTTP {}", status.as_u16())
    } else {
        message
    };
    DockerError::status(status.as_u16(), message)
}

/// Percent-encodes a path segment or query value.
pub fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn label_filter(label: &str, extra: &[(&str, &str)]) -> String {
    let mut filters = serde_json::Map::new();
    filters.insert("label".into(), json!([label]));
    for (key, value) in extra {
        filters.insert((*key).into(), json!([value]));
    }
    encode(&Value::Object(filters).to_string())
}

pub fn registry_auth_header(auth: &RegistryAuth) -> String {
    let payload = json!({
        "username": auth.username,
        "password": auth.password,
        "serveraddress": auth.server,
    });
    base64::engine::general_purpose::URL_SAFE.encode(payload.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawVersion {
    version: String,
    api_version: String,
    #[serde(default)]
    min_a_p_i_version: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RawContainer {
    id: String,
    name: String,
    restart_count: i64,
    config: RawContainerConfig,
    state: RawState,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RawContainerConfig {
    image: String,
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RawState {
    status: String,
    running: bool,
    started_at: String,
    exit_code: i64,
    error: String,
    health: Option<RawHealth>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RawHealth {
    status: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RawSummary {
    id: String,
    names: Vec<String>,
    image: String,
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RawImage {
    id: String,
    config: Option<RawImageConfig>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RawImageConfig {
    volumes: Option<BTreeMap<String, Value>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RawNetwork {
    id: String,
    name: String,
    labels: Option<BTreeMap<String, String>>,
    containers: Option<BTreeMap<String, RawEndpoint>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RawEndpoint {
    name: String,
}

impl From<RawNetwork> for NetworkInfo {
    fn from(raw: RawNetwork) -> Self {
        Self {
            id: raw.id,
            name: raw.name,
            labels: raw.labels.unwrap_or_default(),
            containers: raw.containers.unwrap_or_default().into_values().map(|e| e.name).collect(),
        }
    }
}

/// CPU and memory from a one-shot stats sample, computed as `docker stats` does.
pub fn stats_from_json(value: &Value) -> Stats {
    let get = |path: &[&str]| -> u64 {
        let mut current = value;
        for key in path {
            current = &current[*key];
        }
        current.as_u64().unwrap_or(0)
    };
    let usage = get(&["memory_stats", "usage"]);
    let cache = get(&["memory_stats", "stats", "inactive_file"]).max(get(&["memory_stats", "stats", "cache"]));
    let cpu = get(&["cpu_stats", "cpu_usage", "total_usage"]);
    let pre_cpu = get(&["precpu_stats", "cpu_usage", "total_usage"]);
    let system = get(&["cpu_stats", "system_cpu_usage"]);
    let pre_system = get(&["precpu_stats", "system_cpu_usage"]);
    let cpus = get(&["cpu_stats", "online_cpus"]).max(1);
    let cpu_delta = cpu.saturating_sub(pre_cpu);
    let system_delta = system.saturating_sub(pre_system);
    let cpu_percent = if cpu_delta > 0 && system_delta > 0 {
        cpu_delta as f64 / system_delta as f64 * cpus as f64 * 100.0
    } else {
        0.0
    };
    Stats {
        memory_bytes: usage.saturating_sub(cache.min(usage)),
        cpu_percent,
    }
}

/// Reads one line of a pull's progress stream: progress text, or the error it reports.
pub fn pull_line(line: &str) -> Result<Option<String>, String> {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Ok(None);
    };
    if let Some(error) = value["errorDetail"]["message"].as_str().or(value["error"].as_str()) {
        return Err(error.to_string());
    }
    let parts: Vec<&str> = ["id", "status", "progress"]
        .iter()
        .filter_map(|key| value[*key].as_str())
        .filter(|s| !s.is_empty())
        .collect();
    Ok((!parts.is_empty()).then(|| parts.join(" ")))
}

pub fn event_from_json(value: &Value) -> DockerEvent {
    let attributes = value["Actor"]["Attributes"]
        .as_object()
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                .collect()
        })
        .unwrap_or_default();
    DockerEvent {
        kind: value["Type"].as_str().unwrap_or_default().to_string(),
        action: value["Action"].as_str().unwrap_or_default().to_string(),
        id: value["Actor"]["ID"].as_str().unwrap_or_default().to_string(),
        attributes,
    }
}

impl Docker for EngineClient {
    fn version(&self) -> BoxFuture<'_, DockerResult<VersionInfo>> {
        Box::pin(async move {
            // Unversioned, so it answers whatever API version the daemon speaks.
            let response = self
                .http
                .request(Method::GET, "/version", &[], Body::Empty, DEFAULT_TIMEOUT, MAX_RESPONSE)
                .await
                .map_err(transport_error)?;
            if !response.status.is_success() {
                return Err(api_error(response.status, &response.body));
            }
            let raw: RawVersion = serde_json::from_slice(&response.body)
                .map_err(|e| DockerError::new(format!("decode /version: {e}")))?;
            Ok(VersionInfo {
                version: raw.version,
                api_version: raw.api_version,
                min_api_version: raw.min_a_p_i_version,
            })
        })
    }

    fn inspect_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<Option<ContainerInfo>>> {
        Box::pin(async move {
            let raw: RawContainer =
                match self.call_json(Method::GET, format!("/containers/{}/json", encode(name)), Body::Empty).await {
                    Ok(raw) => raw,
                    Err(error) if error.is_not_found() => return Ok(None),
                    Err(error) => return Err(error),
                };
            Ok(Some(ContainerInfo {
                id: raw.id,
                name: raw.name.trim_start_matches('/').to_string(),
                image: raw.config.image,
                labels: raw.config.labels.unwrap_or_default(),
                status: raw.state.status,
                running: raw.state.running,
                started_at: raw.state.started_at,
                restart_count: raw.restart_count,
                exit_code: raw.state.exit_code,
                error: raw.state.error,
                health: raw.state.health.map(|h| h.status).filter(|s| !s.is_empty()),
            }))
        })
    }

    fn list_containers<'a>(&'a self, label: &'a str) -> BoxFuture<'a, DockerResult<Vec<ContainerSummary>>> {
        Box::pin(async move {
            let raw: Vec<RawSummary> = self
                .call_json(
                    Method::GET,
                    format!("/containers/json?all=true&filters={}", label_filter(label, &[])),
                    Body::Empty,
                )
                .await?;
            Ok(raw
                .into_iter()
                .map(|r| ContainerSummary {
                    id: r.id,
                    names: r.names,
                    image: r.image,
                    labels: r.labels.unwrap_or_default(),
                })
                .collect())
        })
    }

    fn create_container<'a>(&'a self, name: &'a str, spec: &'a ContainerSpec) -> BoxFuture<'a, DockerResult<String>> {
        Box::pin(async move {
            let created: Value = self
                .call_json(
                    Method::POST,
                    format!("/containers/create?name={}", encode(name)),
                    Body::json(&spec.to_engine_json()),
                )
                .await?;
            Ok(created["Id"].as_str().unwrap_or_default().to_string())
        })
    }

    fn start_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(self.call_empty(Method::POST, format!("/containers/{}/start", encode(name)), Body::Empty))
    }

    fn stop_container<'a>(&'a self, name: &'a str, timeout_secs: u32) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            let endpoint = format!("/containers/{}/stop?t={timeout_secs}", encode(name));
            let timeout = DEFAULT_TIMEOUT + Duration::from_secs(timeout_secs.into());
            match self.call(Method::POST, endpoint.clone(), Body::Empty, timeout).await {
                Err(error) if error.is_not_found() => Ok(()),
                other => other.map(|_| ()),
            }
        })
    }

    fn restart_container<'a>(&'a self, name: &'a str, timeout_secs: u32) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            let endpoint = format!("/containers/{}/restart?t={timeout_secs}", encode(name));
            let timeout = DEFAULT_TIMEOUT + Duration::from_secs(timeout_secs.into());
            self.call(Method::POST, endpoint.clone(), Body::Empty, timeout).await.map(|_| ())
        })
    }

    fn remove_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            let endpoint = format!("/containers/{}?force=true&v=false", encode(name));
            match self.call_empty(Method::DELETE, endpoint.clone(), Body::Empty).await {
                Err(error) if error.is_not_found() => Ok(()),
                other => other,
            }
        })
    }

    fn rename_container<'a>(&'a self, name: &'a str, new_name: &'a str) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(self.call_empty(
            Method::POST,
            format!("/containers/{}/rename?name={}", encode(name), encode(new_name)),
            Body::Empty,
        ))
    }

    fn wait_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<i64>> {
        Box::pin(async move {
            let endpoint = format!("/containers/{}/wait?condition=not-running", encode(name));
            let (_, body) = self
                .call(Method::POST, endpoint, Body::Empty, Duration::from_secs(600))
                .await?;
            let value: Value = serde_json::from_slice(&body).unwrap_or_default();
            if let Some(message) = value["Error"]["Message"].as_str().filter(|m| !m.is_empty()) {
                return Err(DockerError::new(message));
            }
            Ok(value["StatusCode"].as_i64().unwrap_or(-1))
        })
    }

    fn logs<'a>(&'a self, name: &'a str, tail: usize) -> BoxFuture<'a, DockerResult<String>> {
        Box::pin(async move {
            let endpoint = format!(
                "/containers/{}/logs?stdout=true&stderr=true&timestamps=true&tail={tail}",
                encode(name)
            );
            let (_, body) = self.call(Method::GET, endpoint.clone(), Body::Empty, DEFAULT_TIMEOUT).await?;
            Ok(demux_logs(&body))
        })
    }

    fn stats<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<Stats>> {
        Box::pin(async move {
            let value: Value = self
                .call_json(Method::GET, format!("/containers/{}/stats?stream=false", encode(name)), Body::Empty)
                .await?;
            Ok(stats_from_json(&value))
        })
    }

    fn inspect_image<'a>(&'a self, reference: &'a str) -> BoxFuture<'a, DockerResult<Option<ImageInfo>>> {
        Box::pin(async move {
            let raw: RawImage =
                match self.call_json(Method::GET, format!("/images/{}/json", encode(reference)), Body::Empty).await {
                    Ok(raw) => raw,
                    Err(error) if error.is_not_found() => return Ok(None),
                    Err(error) => return Err(error),
                };
            Ok(Some(ImageInfo {
                id: raw.id,
                volumes: raw
                    .config
                    .and_then(|c| c.volumes)
                    .map(|v| v.into_keys().collect())
                    .unwrap_or_default(),
            }))
        })
    }

    fn pull_image<'a>(
        &'a self,
        reference: &'a str,
        auth: Option<&'a RegistryAuth>,
        progress: mpsc::UnboundedSender<String>,
    ) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            let header = auth.map(registry_auth_header);
            let headers: Vec<(&str, &str)> = header
                .as_deref()
                .map(|value| vec![("x-registry-auth", value)])
                .unwrap_or_default();
            let endpoint = Self::path(&format!("/images/create?fromImage={}", encode(reference)));
            let work = async {
                let response = self
                    .http
                    .send(Method::POST, &endpoint, &headers, Body::Empty)
                    .await
                    .map_err(transport_error)?;
                let status = response.status();
                if !status.is_success() {
                    let body = read_limited(response.into_body(), 1 << 20).await.map_err(transport_error)?;
                    return Err(api_error(status, &body));
                }
                let mut lines = LineReader::new(response.into_body());
                while let Some(line) = lines.next_line().await.map_err(transport_error)? {
                    match pull_line(&line) {
                        Ok(Some(text)) => {
                            let _ = progress.send(text);
                        }
                        Ok(None) => {}
                        Err(error) => return Err(DockerError::new(format!("pull {reference}: {error}"))),
                    }
                }
                Ok(())
            };
            tokio::time::timeout(PULL_TIMEOUT, work)
                .await
                .map_err(|_| DockerError::new(format!("pull {reference} timed out")))?
        })
    }

    fn remove_image<'a>(&'a self, reference: &'a str) -> BoxFuture<'a, DockerResult<bool>> {
        Box::pin(async move {
            let endpoint = format!("/images/{}?force=false&noprune=false", encode(reference));
            match self.call_empty(Method::DELETE, endpoint.clone(), Body::Empty).await {
                Ok(()) => Ok(true),
                Err(error) if error.is_not_found() => Ok(true),
                Err(error) if error.status == Some(409) => Ok(false),
                Err(error) => Err(error),
            }
        })
    }

    fn inspect_network<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<Option<NetworkInfo>>> {
        Box::pin(async move {
            match self
                .call_json::<RawNetwork>(Method::GET, format!("/networks/{}", encode(name)), Body::Empty)
                .await
            {
                Ok(raw) => Ok(Some(raw.into())),
                Err(error) if error.is_not_found() => Ok(None),
                Err(error) => Err(error),
            }
        })
    }

    fn list_networks<'a>(&'a self, label: &'a str) -> BoxFuture<'a, DockerResult<Vec<NetworkInfo>>> {
        Box::pin(async move {
            let raw: Vec<RawNetwork> = self
                .call_json(Method::GET, format!("/networks?filters={}", label_filter(label, &[])), Body::Empty)
                .await?;
            Ok(raw.into_iter().map(Into::into).collect())
        })
    }

    fn create_network<'a>(
        &'a self,
        name: &'a str,
        labels: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(self.call_empty(
            Method::POST,
            "/networks/create".into(),
            Body::json(&json!({
                "Name": name,
                "Driver": "bridge",
                "Attachable": false,
                "Labels": labels,
            })),
        ))
    }

    fn connect_network<'a>(
        &'a self,
        network: &'a str,
        container: &'a str,
        aliases: &'a [&'a str],
    ) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(self.call_empty(
            Method::POST,
            format!("/networks/{}/connect", encode(network)),
            Body::json(&json!({ "Container": container, "EndpointConfig": { "Aliases": aliases } })),
        ))
    }

    fn disconnect_network<'a>(&'a self, network: &'a str, container: &'a str) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            let result = self
                .call_empty(
                    Method::POST,
                    format!("/networks/{}/disconnect", encode(network)),
                    Body::json(&json!({ "Container": container, "Force": true })),
                )
                .await;
            match result {
                Err(error) if error.is_not_found() || error.message.contains("not connected") => Ok(()),
                other => other,
            }
        })
    }

    fn remove_network<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            match self.call_empty(Method::DELETE, format!("/networks/{}", encode(name)), Body::Empty).await {
                Err(error) if error.is_not_found() => Ok(()),
                other => other,
            }
        })
    }

    fn events<'a>(&'a self, label: &'a str, sink: mpsc::Sender<DockerEvent>) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            let endpoint = Self::path(&format!("/events?filters={}", label_filter(label, &[("type", "container")])));
            let response = self
                .http
                .send(Method::GET, &endpoint, &[], Body::Empty)
                .await
                .map_err(transport_error)?;
            let status = response.status();
            if !status.is_success() {
                let body = read_limited(response.into_body(), 1 << 20).await.map_err(transport_error)?;
                return Err(api_error(status, &body));
            }
            let mut lines = LineReader::new(response.into_body());
            while let Some(line) = lines.next_line().await.map_err(transport_error)? {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if sink.send(event_from_json(&value)).await.is_err() {
                    return Ok(());
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_path_segments() {
        assert_eq!(encode("ghcr.io/a/b:1.0"), "ghcr.io%2Fa%2Fb%3A1.0");
        assert_eq!(encode("dendrophylax-abc"), "dendrophylax-abc");
    }

    #[test]
    fn auth_header_is_url_safe_base64_json() {
        let header = registry_auth_header(&RegistryAuth {
            username: "u".into(),
            password: "p?>".into(),
            server: "ghcr.io".into(),
        });
        let decoded = base64::engine::general_purpose::URL_SAFE.decode(header).unwrap();
        let value: Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(value["serveraddress"], "ghcr.io");
        assert_eq!(value["password"], "p?>");
    }

    #[test]
    fn pull_progress_and_errors() {
        assert_eq!(
            pull_line(r#"{"status":"Downloading","id":"abc","progress":"[==>   ]"}"#),
            Ok(Some("abc Downloading [==>   ]".into()))
        );
        assert_eq!(
            pull_line(r#"{"errorDetail":{"message":"denied"},"error":"denied"}"#),
            Err("denied".into())
        );
        assert_eq!(pull_line("not json"), Ok(None));
    }

    #[test]
    fn stats_compute_cpu_and_memory() {
        let value = json!({
            "memory_stats": {"usage": 1000, "stats": {"inactive_file": 200}},
            "cpu_stats": {"cpu_usage": {"total_usage": 300}, "system_cpu_usage": 2000, "online_cpus": 4},
            "precpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 1000}
        });
        let stats = stats_from_json(&value);
        assert_eq!(stats.memory_bytes, 800);
        assert!((stats.cpu_percent - 80.0).abs() < 1e-9);
    }

    #[test]
    fn events_parse() {
        let event = event_from_json(&json!({
            "Type": "container", "Action": "die",
            "Actor": {"ID": "abc", "Attributes": {"io.dendrophylax.app": "app_x", "exitCode": "1"}}
        }));
        assert_eq!(event.action, "die");
        assert_eq!(event.attributes["io.dendrophylax.app"], "app_x");
    }
}
