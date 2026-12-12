//! Per-application limits, stop timeouts and snapshot exclusions.

mod common;

use std::fs;

use common::*;
use dendrophylax::{
    domain::job::{JobPayload, JobStatus, NewJob},
    runtime::container_name,
};
use serde_json::json;

fn limited(release: &str) -> serde_json::Value {
    let mut spec = container_spec(release, json!({}));
    spec["services"][0]["limits"] =
        json!({"memory_mb": 1536, "cpu_percent": 200, "tmp_mb": 256, "stop_timeout_seconds": 45});
    spec["services"][0]["snapshot_exclude"] = json!(["backups", "cache/tmp"]);
    spec
}

#[tokio::test]
async fn limits_shape_the_container_and_its_stops() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    let (_, job) = host.apply(APP_A, limited(&release.id)).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");

    let spec = host.docker.container(&container_name(APP_A)).unwrap().spec;
    assert_eq!(spec.memory_bytes, 1536 << 20);
    assert_eq!(spec.nano_cpus, 2_000_000_000);
    assert_eq!(spec.tmpfs["/tmp"], format!("rw,noexec,nosuid,size={},mode=1777", 256u64 << 20));

    let job = host.enqueue_and_run(restart(APP_A)).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let job = host
        .enqueue_and_run(NewJob::new(JobPayload::Snapshot { app_id: APP_A.into(), reason: "x".into() }))
        .await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let stops = host.docker.with(|s| s.stops.clone());
    let app_stops: Vec<_> = stops.iter().filter(|(n, _)| n == &container_name(APP_A)).collect();
    assert!(!app_stops.is_empty());
    assert!(app_stops.iter().all(|(_, t)| *t == 45), "{app_stops:?}");
}

#[tokio::test]
async fn defaults_apply_without_limits() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    let (_, job) = host.apply(APP_A, container_spec(&release.id, json!({}))).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let spec = host.docker.container(&container_name(APP_A)).unwrap().spec;
    assert_eq!(spec.memory_bytes, host.runtime.settings.memory_bytes);
    assert!(spec.tmpfs["/tmp"].contains(&format!("size={}", 64u64 << 20)));
}

#[tokio::test]
async fn excluded_paths_skip_snapshots_and_survive_restores() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    let (_, job) = host.apply(APP_A, limited(&release.id)).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");

    let data = host.data_dir(APP_A);
    fs::write(data.join("db"), "v1").unwrap();
    fs::create_dir_all(data.join("backups")).unwrap();
    fs::write(data.join("backups/old.zip"), "big").unwrap();
    fs::create_dir_all(data.join("cache/tmp")).unwrap();
    fs::write(data.join("cache/tmp/scratch"), "s").unwrap();
    fs::write(data.join("cache/keep"), "k").unwrap();

    let job = host
        .enqueue_and_run(NewJob::new(JobPayload::Snapshot { app_id: APP_A.into(), reason: "x".into() }))
        .await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let snapshot = job.result.unwrap().snapshot.unwrap();

    // The archive holds neither excluded path.
    let tar = flate2::read::GzDecoder::new(fs::File::open(dendrophylax::layout::Layout::new(&host.config.data_root, &host.config.docker_data_root).snapshot_file(APP_A, &snapshot.id)).unwrap());
    let names: Vec<String> = tar::Archive::new(tar)
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(names.contains(&"db".to_string()) && names.contains(&"cache/keep".to_string()), "{names:?}");
    assert!(!names.iter().any(|n| n.starts_with("backups") || n.starts_with("cache/tmp")), "{names:?}");

    // A restore brings back the data but leaves the excluded paths as they are now.
    fs::write(data.join("db"), "v2").unwrap();
    fs::write(data.join("backups/new.zip"), "newer").unwrap();
    let job = host
        .enqueue_and_run(NewJob::new(JobPayload::Restore { app_id: APP_A.into(), snapshot_id: snapshot.id.clone() }))
        .await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert_eq!(fs::read_to_string(data.join("db")).unwrap(), "v1");
    assert_eq!(fs::read_to_string(data.join("backups/old.zip")).unwrap(), "big");
    assert_eq!(fs::read_to_string(data.join("backups/new.zip")).unwrap(), "newer");
    assert_eq!(fs::read_to_string(data.join("cache/tmp/scratch")).unwrap(), "s");
}

#[tokio::test]
async fn bad_limits_and_exclusions_are_refused() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    for (field, value) in [
        ("limits", json!({"memory_mb": 32})),
        ("limits", json!({"memory_mb": 256, "tmp_mb": 512})),
        ("limits", json!({"stop_timeout_seconds": 0})),
        ("limits", json!({"swap": 1})),
        ("snapshot_exclude", json!(["../etc"])),
        ("snapshot_exclude", json!(["/abs"])),
        ("snapshot_exclude", json!(["a", "a"])),
    ] {
        let mut spec = container_spec(&release.id, json!({}));
        spec["services"][0][field] = value.clone();
        let parsed: Result<dendrophylax::domain::spec::ApplicationSpec, _> = serde_json::from_value(spec);
        let refused = match parsed {
            Err(_) => true,
            Ok(spec) => spec.validate(None).is_err(),
        };
        assert!(refused, "{field} {value} was accepted");
    }
}

#[tokio::test]
async fn changing_only_exclusions_does_not_redeploy() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    let (_, job) = host.apply(APP_A, container_spec(&release.id, json!({}))).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let before = host.docker.container(&container_name(APP_A)).unwrap().id;
    let mut spec = container_spec(&release.id, json!({}));
    spec["services"][0]["snapshot_exclude"] = json!(["backups"]);
    let (_, job) = host.apply(APP_A, spec).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert_eq!(host.docker.container(&container_name(APP_A)).unwrap().id, before);
}
