mod common;

use std::{collections::BTreeMap, fs, time::Duration};

use common::*;
use dendrophylax::{
    docker::{ContainerSpec, Docker},
    domain::job::{JobPayload, JobStatus, NewJob},
    runtime::container_name,
};
use serde_json::json;
use tokio::sync::watch;

async fn deployed(host: &Host) {
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    let (_, job) = host.apply(APP_A, container_spec(&release.id, json!({}))).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
}

#[tokio::test]
async fn restart_snapshot_restore_and_reset() {
    let host = Host::new().await;
    deployed(&host).await;
    let data = host.data_dir(APP_A);
    fs::write(data.join("state"), "original").unwrap();

    let job = host.enqueue_and_run(restart(APP_A)).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert_eq!(job.result.unwrap().runtime.unwrap().health.as_deref(), Some("healthy"));

    let job = host
        .enqueue_and_run(NewJob::new(JobPayload::Snapshot { app_id: APP_A.into(), reason: "before upgrade".into() }))
        .await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let snapshot = job.result.unwrap().snapshot.unwrap();
    assert_eq!(snapshot.reason, "before upgrade");
    assert_eq!(snapshot.revision, Some(1));
    // The runtime was stopped for the snapshot and started again.
    let calls = host.docker.calls();
    let stop = calls.iter().rposition(|c| c == &format!("stop {}", container_name(APP_A))).unwrap();
    let start = calls.iter().rposition(|c| c == &format!("start {}", container_name(APP_A))).unwrap();
    assert!(stop < start);
    assert!(host.docker.container(&container_name(APP_A)).unwrap().running);

    fs::write(data.join("state"), "changed").unwrap();
    let job = host
        .enqueue_and_run(NewJob::new(JobPayload::Restore { app_id: APP_A.into(), snapshot_id: snapshot.id.clone() }))
        .await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert_eq!(fs::read_to_string(data.join("state")).unwrap(), "original");

    let job = host
        .enqueue_and_run(NewJob::new(JobPayload::ResetData { app_id: APP_A.into(), snapshot_first: true }))
        .await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let reset = job.result.unwrap().data_reset.unwrap();
    assert!(reset.snapshot_id.is_some());
    assert_eq!(fs::read_dir(&data).unwrap().count(), 0);
    assert!(host.docker.container(&container_name(APP_A)).unwrap().running);
}

#[tokio::test]
async fn static_sites_have_no_data_commands() {
    let host = Host::new().await;
    let release = host.static_release(APP_A).await;
    host.apply(APP_A, static_spec(&release.id)).await;
    let job = host
        .enqueue_and_run(NewJob::new(JobPayload::Snapshot { app_id: APP_A.into(), reason: String::new() }))
        .await;
    assert_eq!(job.status, JobStatus::Failed);
    assert!(job.error.unwrap().contains("static sites have no persistent data"));
}

#[tokio::test]
async fn snapshots_are_pruned_to_the_retention_count() {
    let host = Host::with_config(|c| c.snapshot_retention = 2).await;
    deployed(&host).await;
    for i in 0..4 {
        let job = host
            .enqueue_and_run(NewJob::new(JobPayload::Snapshot { app_id: APP_A.into(), reason: format!("n{i}") }))
            .await;
        assert_eq!(job.status, JobStatus::Succeeded);
    }
    let snapshots = host.store.list_snapshots(APP_A.into()).await.unwrap();
    let reasons: Vec<_> = snapshots.iter().map(|s| s.reason.as_str()).collect();
    assert_eq!(reasons, ["n3", "n2"]);
    let files = fs::read_dir(host.config.data_root.join(format!("applications/{APP_A}/snapshots"))).unwrap().count();
    assert_eq!(files, 2);
}

#[tokio::test]
async fn cleanup_removes_what_no_retained_state_uses() {
    let host = Host::with_config(|c| {
        c.release_grace = Duration::from_millis(1);
        c.revision_retention = 1;
    })
    .await;
    host.docker.add_image("app:1", &[]);
    host.docker.add_image("app:2", &[]);
    let one = host.image_release(APP_A, "app:1").await;
    let two = host.image_release(APP_A, "app:2").await;
    let unused = host.static_release(APP_A).await;
    host.store.record_image("app:1".into(), Some(APP_A.into())).await.unwrap();
    host.store.record_image("app:2".into(), Some(APP_A.into())).await.unwrap();
    host.apply(APP_A, container_spec(&one.id, json!({}))).await;
    host.apply(APP_A, container_spec(&two.id, json!({}))).await;

    // An orphan from an application Dendrophylax no longer knows, and a stray probe.
    let mut labels = BTreeMap::new();
    labels.insert("io.dendrophylax.managed".to_string(), "true".to_string());
    labels.insert("io.dendrophylax.app".to_string(), APP_B.to_string());
    host.docker.create_network("dphnet-orphan", &labels).await.unwrap();
    let orphan = ContainerSpec { image: "app:1".into(), network: "dphnet-orphan".into(), labels: labels.clone(), ..ContainerSpec::default() };
    host.docker.create_container("dendrophylax-orphan", &orphan).await.unwrap();
    let mut probe_labels = labels.clone();
    probe_labels.insert("io.dendrophylax.app".into(), APP_A.into());
    probe_labels.insert("io.dendrophylax.ephemeral".into(), "true".into());
    let probe = ContainerSpec { image: STATIC_IMAGE.into(), network: "dphnet-orphan".into(), labels: probe_labels, ..ContainerSpec::default() };
    host.docker.create_container("dphprobe-stray", &probe).await.unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;

    let job = host.enqueue_and_run(cleanup()).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let report = job.result.unwrap().cleanup.unwrap();
    assert_eq!(report.removed_containers, 2);
    assert_eq!(report.removed_networks, 1);
    assert_eq!(report.removed_revisions, 1, "revision 1 is beyond retention");
    // Release one lost its last revision; the unused static release was never referenced.
    assert_eq!(report.removed_releases, 2);
    assert!(host.store.get_release(unused.id.clone()).await.unwrap().is_none());
    assert!(!host.config.data_root.join(format!("releases/{APP_A}/{}", unused.id)).exists());
    assert!(host.store.get_release(two.id.clone()).await.unwrap().is_some());
    // app:1 is unused; app:2 runs.
    assert_eq!(report.removed_images, 1);
    assert_eq!(host.store.list_images().await.unwrap(), vec!["app:2".to_string()]);
    assert!(host.docker.container(&container_name(APP_A)).unwrap().running);
}

#[tokio::test]
async fn docker_events_update_status_and_routes() {
    let host = Host::new().await;
    deployed(&host).await;
    assert!(host.last_caddyfile().contains("reverse_proxy dendrophylax-"));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let watcher = tokio::spawn(std::sync::Arc::clone(&host.runtime).watch_events(shutdown_rx));
    tokio::time::sleep(Duration::from_millis(20)).await;
    host.docker.kill(&container_name(APP_A), 137);

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let status = host.runtime.cached_status(APP_A).unwrap();
            if status.state == "exited" {
                assert!(status.error.unwrap().contains("exited unexpectedly"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("status was not updated from the event");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(host.last_caddyfile().contains("respond \"application unavailable\" 503"));
    shutdown_tx.send(true).unwrap();
    watcher.await.unwrap();
}

#[tokio::test]
async fn status_logs_and_storage_views() {
    let host = Host::new().await;
    deployed(&host).await;
    fs::write(host.data_dir(APP_A).join("state"), "12345").unwrap();
    let status = host.runtime.app_status(APP_A).await.unwrap();
    assert_eq!(status.state, "running");
    assert_eq!(status.revision, Some(1));
    assert_eq!(status.memory_bytes, Some(1024));
    assert_eq!(status.health.as_deref(), Some("healthy"));
    assert!(host.runtime.logs(APP_A, 10).await.unwrap().contains("log line"));
    let storage = host.runtime.storage(APP_A).await.unwrap();
    assert_eq!(storage.data_bytes, 5);
    assert_eq!(storage.container_path.as_deref(), Some("/data"));
}

#[tokio::test]
async fn health_reports_docker_and_registries() {
    let host = Host::new().await;
    let health = host.runtime.health().await;
    assert_eq!(health["docker"]["version"], "fake");
    assert!(health["error"].is_null());
}

#[tokio::test]
async fn a_restarted_daemon_keeps_live_applications_routed() {
    let host = Host::new().await;
    deployed(&host).await;
    // A fresh runtime over the same store and Docker: nothing cached yet.
    let fresh = dendrophylax::runtime::Runtime::new(
        std::sync::Arc::clone(&host.store),
        host.docker.clone(),
        host.runner.clone(),
        host.caddy.clone(),
        dendrophylax::layout::Layout::new(&host.config.data_root, &host.config.docker_data_root),
        dendrophylax::runtime::Settings::from_config(&host.config),
    );
    fresh.seed_statuses().await.unwrap();
    fresh.refresh_routes().await.unwrap();
    assert!(host.last_caddyfile().contains(&format!("reverse_proxy {}:8080", container_name(APP_A))));
}
