#![allow(dead_code)]

use std::sync::Arc;

use dendrophylax::{domain::job::{JobPayload, NewJob}, storage::Store};

pub const APP_A: &str = "app_aaaaaaaaaaaaaaaaaaaaaaaa";
pub const APP_B: &str = "app_bbbbbbbbbbbbbbbbbbbbbbbb";

pub async fn store() -> Arc<Store> {
    Arc::new(Store::memory().await.expect("failed to create test database"))
}

pub fn reconcile(app: &str) -> NewJob {
    NewJob::new(JobPayload::Reconcile { app_id: app.into(), restore_snapshot: None, retry: false })
}

pub fn restart(app: &str) -> NewJob {
    NewJob::new(JobPayload::Restart { app_id: app.into() })
}

pub fn cleanup() -> NewJob {
    NewJob::new(JobPayload::Cleanup {})
}

use std::path::PathBuf;

use dendrophylax::{
    archive::build_zip,
    caddy::FakeCaddy,
    config::Config,
    docker::fake::FakeDocker,
    domain::{job::Job, release::Release, spec::ApplicationSpec},
    layout::Layout,
    process::FakeRunner,
    releases::{ArchiveKind, Releases, StagedUpload},
    runtime::{HostExecutor, Runtime, Settings},
    storage::Revision,
    util::sha256::digest_hex,
    worker::Worker,
};

pub const STATIC_IMAGE: &str = "dendrophylax-static:local";
pub const CADDY: &str = "dendrophylax-caddy";

/// A full host: real store, runtime and worker, with fake Docker, Caddy and builds.
pub struct Host {
    pub dir: PathBuf,
    pub config: Config,
    pub store: Arc<Store>,
    pub docker: Arc<FakeDocker>,
    pub runner: Arc<FakeRunner>,
    pub caddy: Arc<FakeCaddy>,
    pub runtime: Arc<Runtime>,
    pub releases: Arc<Releases>,
    pub worker: Worker<HostExecutor>,
}

impl Host {
    pub async fn new() -> Self {
        Self::with_config(|_| {}).await
    }

    pub async fn with_config(adjust: impl FnOnce(&mut Config)) -> Self {
        let dir = std::env::temp_dir().join(format!("dph-host-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = Config::rooted(&dir);
        adjust(&mut config);
        let store = store().await;
        let docker = Arc::new(FakeDocker::new());
        docker.add_image(STATIC_IMAGE, &[]);
        let runner = Arc::new(FakeRunner::default());
        let caddy = Arc::new(FakeCaddy::default());
        let layout = Layout::new(&config.data_root, &config.docker_data_root);
        let runtime = Arc::new(Runtime::new(
            Arc::clone(&store),
            docker.clone(),
            runner.clone(),
            caddy.clone(),
            layout.clone(),
            Settings::from_config(&config),
        ));
        runtime.connect().await.unwrap();
        let releases = Arc::new(Releases::new(layout, Arc::clone(&store)));
        let worker = Worker::new(Arc::clone(&store), HostExecutor::new(Arc::clone(&runtime)))
            .with_concurrency(1, 1);
        Self { dir, config, store, docker, runner, caddy, runtime, releases, worker }
    }

    pub async fn archive_release(&self, app: &str, kind: ArchiveKind, files: &[(&str, &[u8], u32)]) -> Release {
        let bytes = build_zip(files);
        let path = self.releases.staging_path();
        std::fs::write(&path, &bytes).unwrap();
        let sha = digest_hex(&bytes);
        self.releases
            .create_from_archive(app, kind, StagedUpload { path, sha256: sha.clone(), size: bytes.len() as u64 }, &sha, Some("1.0".into()), None)
            .await
            .unwrap()
    }

    pub async fn static_release(&self, app: &str) -> Release {
        self.archive_release(app, ArchiveKind::Static, &[("dist/index.html", b"<h1>hello</h1>", 0o100644)]).await
    }

    pub async fn source_release(&self, app: &str) -> Release {
        self.archive_release(
            app,
            ArchiveKind::Source,
            &[("Dockerfile", b"FROM scratch\n", 0o100644), ("main.go", b"package main", 0o100644)],
        )
        .await
    }

    pub async fn image_release(&self, app: &str, image: &str) -> Release {
        self.releases.create_image(app, image, None, None, None).await.unwrap()
    }

    /// Stores a spec and runs the reconcile it queues.
    pub async fn apply(&self, app: &str, spec: serde_json::Value) -> (Revision, Job) {
        let spec: ApplicationSpec = serde_json::from_value(spec).unwrap();
        let revision = self.store.save_spec(app.into(), spec).await.unwrap();
        self.store.enqueue_job(reconcile(app)).await.unwrap();
        (revision, self.run().await)
    }

    pub async fn run(&self) -> Job {
        self.worker.run_once().await.unwrap().expect("a job to run")
    }

    pub async fn enqueue_and_run(&self, job: NewJob) -> Job {
        self.store.enqueue_job(job).await.unwrap();
        self.run().await
    }

    pub fn data_dir(&self, app: &str) -> PathBuf {
        self.config.data_root.join("applications").join(app).join("data")
    }

    pub fn last_caddyfile(&self) -> String {
        std::fs::read_to_string(self.config.caddy_root.join("sites/dendrophylax-managed.caddy")).unwrap()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // Releases are read-only on disk.
        let _ = std::process::Command::new("chmod").args(["-R", "u+w"]).arg(&self.dir).status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn container_spec(release: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut spec = serde_json::json!({
        "name": "Flowerpress",
        "release": release,
        "desired": "running",
        "domains": [{"hostname": "press.example.com", "primary": true}],
        "health": {"path": "/healthz", "timeout_seconds": 5},
        "services": [{"name": "web", "persistent_path": "/data", "routed": true}]
    });
    if let (Some(base), Some(extra)) = (spec.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    spec
}

pub fn static_spec(release: &str) -> serde_json::Value {
    serde_json::json!({
        "name": "Site",
        "release": release,
        "desired": "running",
        "domains": [{"hostname": "site.example.com"}],
        "services": [{"name": "web", "routed": true}]
    })
}
