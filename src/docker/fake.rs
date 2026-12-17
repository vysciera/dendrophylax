//! An in-memory Docker for tests. Health probes resolve by looking at the
//! probed container's image: images in `unhealthy_images` fail their probe.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Mutex,
};

use tokio::sync::{broadcast, mpsc};

use super::{
    BoxFuture, ContainerInfo, ContainerSpec, ContainerSummary, Docker, DockerError, DockerEvent, DockerResult,
    ImageInfo, NetworkInfo, RegistryAuth, Stats, VersionInfo,
};

#[derive(Debug, Clone)]
pub struct FakeContainer {
    pub id: String,
    pub spec: ContainerSpec,
    pub running: bool,
    pub exit_code: i64,
}

#[derive(Debug, Default)]
pub struct FakeState {
    pub containers: BTreeMap<String, FakeContainer>,
    pub images: BTreeMap<String, ImageInfo>,
    pub networks: BTreeMap<String, NetworkInfo>,
    /// Images that exist remotely and can be pulled.
    pub registry: HashSet<String>,
    pub unhealthy_images: HashSet<String>,
    pub failing_start_images: HashSet<String>,
    pub in_use_images: HashSet<String>,
    pub pulls: Vec<(String, Option<RegistryAuth>)>,
    pub calls: Vec<String>,
    /// Every stop, with the timeout it was given.
    pub stops: Vec<(String, u32)>,
    next_id: u64,
}

pub struct FakeDocker {
    pub state: Mutex<FakeState>,
    events: broadcast::Sender<DockerEvent>,
}

impl Default for FakeDocker {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeDocker {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(FakeState::default()),
            events: broadcast::channel(64).0,
        }
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut FakeState) -> T) -> T {
        f(&mut self.state.lock().expect("fake docker poisoned"))
    }

    /// Makes an image available locally, with the given declared volumes.
    pub fn add_image(&self, reference: &str, volumes: &[&str]) {
        self.with(|s| {
            s.images.insert(
                reference.to_string(),
                ImageInfo {
                    id: format!("sha256:{reference}"),
                    volumes: volumes.iter().map(|v| v.to_string()).collect(),
                },
            )
        });
    }

    pub fn add_remote_image(&self, reference: &str) {
        self.with(|s| s.registry.insert(reference.to_string()));
    }

    pub fn container(&self, name: &str) -> Option<FakeContainer> {
        self.with(|s| s.containers.get(name).cloned())
    }

    pub fn container_names(&self) -> Vec<String> {
        self.with(|s| s.containers.keys().cloned().collect())
    }

    pub fn calls(&self) -> Vec<String> {
        self.with(|s| s.calls.clone())
    }

    /// Simulates a container stopping on its own.
    pub fn kill(&self, name: &str, exit_code: i64) {
        let event = self.with(|s| {
            let container = s.containers.get_mut(name)?;
            container.running = false;
            container.exit_code = exit_code;
            Some(event_for(name, container, "die"))
        });
        if let Some(event) = event {
            let _ = self.events.send(event);
        }
    }

    fn record(&self, call: String) {
        self.with(|s| s.calls.push(call));
    }
}

fn event_for(name: &str, container: &FakeContainer, action: &str) -> DockerEvent {
    let mut attributes = container.spec.labels.clone();
    attributes.insert("name".into(), name.into());
    DockerEvent {
        kind: "container".into(),
        action: action.into(),
        id: container.id.clone(),
        attributes,
    }
}

fn not_found(what: &str) -> DockerError {
    DockerError::status(404, format!("No such {what}"))
}

fn info(name: &str, c: &FakeContainer) -> ContainerInfo {
    ContainerInfo {
        id: c.id.clone(),
        name: name.to_string(),
        image: c.spec.image.clone(),
        labels: c.spec.labels.clone(),
        status: if c.running { "running" } else { "exited" }.into(),
        running: c.running,
        started_at: if c.running { "2026-12-11T00:00:00Z".into() } else { String::new() },
        restart_count: 0,
        exit_code: c.exit_code,
        error: String::new(),
        health: None,
    }
}

fn label_matches(labels: &BTreeMap<String, String>, filter: &str) -> bool {
    match filter.split_once('=') {
        Some((key, value)) => labels.get(key).is_some_and(|v| v == value),
        None => labels.contains_key(filter),
    }
}

/// The container a probe targets: `http://<name>:8080/...` in its command.
fn probe_target(spec: &ContainerSpec) -> Option<String> {
    let url = spec.cmd.as_ref()?.first()?;
    let rest = url.strip_prefix("http://")?;
    Some(rest.split(':').next()?.to_string())
}

impl Docker for FakeDocker {
    fn version(&self) -> BoxFuture<'_, DockerResult<VersionInfo>> {
        Box::pin(async {
            Ok(VersionInfo {
                version: "fake".into(),
                api_version: "1.47".into(),
                min_api_version: "1.24".into(),
            })
        })
    }

    fn inspect_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<Option<ContainerInfo>>> {
        Box::pin(async move { Ok(self.with(|s| s.containers.get(name).map(|c| info(name, c)))) })
    }

    fn list_containers<'a>(&'a self, label: &'a str) -> BoxFuture<'a, DockerResult<Vec<ContainerSummary>>> {
        Box::pin(async move {
            Ok(self.with(|s| {
                s.containers
                    .iter()
                    .filter(|(_, c)| label_matches(&c.spec.labels, label))
                    .map(|(name, c)| ContainerSummary {
                        id: c.id.clone(),
                        names: vec![format!("/{name}")],
                        image: c.spec.image.clone(),
                        labels: c.spec.labels.clone(),
                    })
                    .collect()
            }))
        })
    }

    fn create_container<'a>(&'a self, name: &'a str, spec: &'a ContainerSpec) -> BoxFuture<'a, DockerResult<String>> {
        Box::pin(async move {
            self.record(format!("create {name}"));
            self.with(|s| {
                if s.containers.contains_key(name) {
                    return Err(DockerError::status(409, format!("name {name} is in use")));
                }
                if !s.images.contains_key(&spec.image) {
                    return Err(not_found(&format!("image: {}", spec.image)));
                }
                if !s.networks.contains_key(&spec.network) {
                    return Err(not_found(&format!("network: {}", spec.network)));
                }
                s.next_id += 1;
                let id = format!("{:064x}", s.next_id);
                s.containers.insert(
                    name.to_string(),
                    FakeContainer {
                        id: id.clone(),
                        spec: spec.clone(),
                        running: false,
                        exit_code: 0,
                    },
                );
                Ok(id)
            })
        })
    }

    fn start_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            self.record(format!("start {name}"));
            let event = self.with(|s| {
                let failing = s.failing_start_images.clone();
                let unhealthy = s.unhealthy_images.clone();
                let target_image = s
                    .containers
                    .get(name)
                    .and_then(|c| probe_target(&c.spec))
                    .and_then(|target| s.containers.get(&target).map(|t| t.spec.image.clone()));
                let container = s.containers.get_mut(name).ok_or_else(|| not_found("container"))?;
                if failing.contains(&container.spec.image) {
                    return Err(DockerError::status(500, "container failed to start"));
                }
                if container.spec.labels.get("io.dendrophylax.role").map(String::as_str) == Some("probe") {
                    // Probes run to completion at once.
                    container.running = false;
                    container.exit_code = match target_image {
                        Some(image) if !unhealthy.contains(&image) => 0,
                        _ => 1,
                    };
                    return Ok(None);
                }
                container.running = true;
                Ok(Some(event_for(name, container, "start")))
            })?;
            if let Some(event) = event {
                let _ = self.events.send(event);
            }
            Ok(())
        })
    }

    fn stop_container<'a>(&'a self, name: &'a str, timeout_secs: u32) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            self.record(format!("stop {name}"));
            self.with(|s| {
                s.stops.push((name.to_string(), timeout_secs));
                if let Some(container) = s.containers.get_mut(name) {
                    container.running = false;
                }
            });
            Ok(())
        })
    }

    fn restart_container<'a>(&'a self, name: &'a str, _timeout_secs: u32) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            self.record(format!("restart {name}"));
            self.with(|s| {
                let container = s.containers.get_mut(name).ok_or_else(|| not_found("container"))?;
                container.running = true;
                Ok(())
            })
        })
    }

    fn remove_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            self.record(format!("remove {name}"));
            self.with(|s| {
                let key = s
                    .containers
                    .iter()
                    .find(|(n, c)| n.as_str() == name || c.id == name)
                    .map(|(n, _)| n.clone());
                if let Some(key) = key {
                    s.containers.remove(&key);
                }
            });
            Ok(())
        })
    }

    fn rename_container<'a>(&'a self, name: &'a str, new_name: &'a str) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            self.record(format!("rename {name} {new_name}"));
            self.with(|s| {
                if s.containers.contains_key(new_name) {
                    return Err(DockerError::status(409, "name in use"));
                }
                let container = s.containers.remove(name).ok_or_else(|| not_found("container"))?;
                s.containers.insert(new_name.to_string(), container);
                Ok(())
            })
        })
    }

    fn wait_container<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<i64>> {
        Box::pin(async move {
            self.with(|s| {
                s.containers
                    .get(name)
                    .map(|c| c.exit_code)
                    .ok_or_else(|| not_found("container"))
            })
        })
    }

    fn logs<'a>(&'a self, name: &'a str, _tail: usize) -> BoxFuture<'a, DockerResult<String>> {
        Box::pin(async move {
            self.with(|s| {
                let container = s.containers.get(name).ok_or_else(|| not_found("container"))?;
                Ok(if container.exit_code != 0 {
                    "health endpoint returned HTTP 500\n".to_string()
                } else {
                    format!("log line from {name}\n")
                })
            })
        })
    }

    fn stats<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, DockerResult<Stats>> {
        Box::pin(async {
            Ok(Stats {
                memory_bytes: 1024,
                cpu_percent: 1.5,
            })
        })
    }

    fn inspect_image<'a>(&'a self, reference: &'a str) -> BoxFuture<'a, DockerResult<Option<ImageInfo>>> {
        Box::pin(async move { Ok(self.with(|s| s.images.get(reference).cloned())) })
    }

    fn pull_image<'a>(
        &'a self,
        reference: &'a str,
        auth: Option<&'a RegistryAuth>,
        progress: mpsc::UnboundedSender<String>,
    ) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            self.record(format!("pull {reference}"));
            self.with(|s| {
                s.pulls.push((reference.to_string(), auth.cloned()));
                if !s.registry.contains(reference) {
                    return Err(DockerError::new(format!("pull {reference}: manifest unknown")));
                }
                let _ = progress.send(format!("{reference} Pull complete"));
                s.images.entry(reference.to_string()).or_insert_with(|| ImageInfo {
                    id: format!("sha256:{reference}"),
                    volumes: Vec::new(),
                });
                Ok(())
            })
        })
    }

    fn remove_image<'a>(&'a self, reference: &'a str) -> BoxFuture<'a, DockerResult<bool>> {
        Box::pin(async move {
            self.record(format!("rmi {reference}"));
            self.with(|s| {
                let used = s.in_use_images.contains(reference)
                    || s.containers.values().any(|c| c.spec.image == reference);
                if used {
                    return Ok(false);
                }
                s.images.remove(reference);
                Ok(true)
            })
        })
    }

    fn inspect_network<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<Option<NetworkInfo>>> {
        Box::pin(async move { Ok(self.with(|s| s.networks.get(name).cloned())) })
    }

    fn list_networks<'a>(&'a self, label: &'a str) -> BoxFuture<'a, DockerResult<Vec<NetworkInfo>>> {
        Box::pin(async move {
            Ok(self.with(|s| {
                s.networks
                    .values()
                    .filter(|n| label_matches(&n.labels, label))
                    .cloned()
                    .collect()
            }))
        })
    }

    fn create_network<'a>(
        &'a self,
        name: &'a str,
        labels: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            self.record(format!("network create {name}"));
            self.with(|s| {
                s.networks.insert(
                    name.to_string(),
                    NetworkInfo {
                        id: name.to_string(),
                        name: name.to_string(),
                        labels: labels.clone(),
                        containers: Vec::new(),
                    },
                );
            });
            Ok(())
        })
    }

    fn connect_network<'a>(
        &'a self,
        network: &'a str,
        container: &'a str,
        aliases: &'a [&'a str],
    ) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            self.record(format!("network connect {network} {container} as {}", aliases.join(",")));
            self.with(|s| {
                let network = s.networks.get_mut(network).ok_or_else(|| not_found("network"))?;
                network.containers.push(container.to_string());
                Ok(())
            })
        })
    }

    fn disconnect_network<'a>(&'a self, network: &'a str, container: &'a str) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            self.with(|s| {
                if let Some(network) = s.networks.get_mut(network) {
                    network.containers.retain(|c| c != container);
                }
            });
            Ok(())
        })
    }

    fn remove_network<'a>(&'a self, name: &'a str) -> BoxFuture<'a, DockerResult<()>> {
        Box::pin(async move {
            self.record(format!("network rm {name}"));
            self.with(|s| s.networks.remove(name));
            Ok(())
        })
    }

    fn events<'a>(&'a self, label: &'a str, sink: mpsc::Sender<DockerEvent>) -> BoxFuture<'a, DockerResult<()>> {
        let mut receiver = self.events.subscribe();
        Box::pin(async move {
            loop {
                match receiver.recv().await {
                    Ok(event) => {
                        if !label_matches(&event.attributes, label) {
                            continue;
                        }
                        if sink.send(event).await.is_err() {
                            return Ok(());
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        })
    }
}

