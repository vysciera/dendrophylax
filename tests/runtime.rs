mod common;

use std::{fs, os::unix::fs::PermissionsExt};

use common::*;
use dendrophylax::{
    domain::job::{JobPayload, JobStatus, NewJob},
    runtime::{candidate_name, container_name, network_name, previous_name},
};
use serde_json::json;

#[tokio::test]
async fn deploys_a_static_site_behind_caddy() {
    let host = Host::new().await;
    let release = host.static_release(APP_A).await;
    let (_, job) = host.apply(APP_A, static_spec(&release.id)).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");

    let container = host.docker.container(&container_name(APP_A)).expect("stable container");
    assert!(container.running);
    assert_eq!(container.spec.image, STATIC_IMAGE);
    assert_eq!(container.spec.entrypoint.as_deref(), Some(&["/usr/local/bin/dendrophylax".to_string(), "serve-static".to_string()][..]));
    let site = host.config.data_root.join(format!("releases/{APP_A}/{}/site", release.id));
    assert_eq!(container.spec.binds, vec![format!("{}:/site:ro", site.display())]);
    assert_eq!(fs::read_to_string(site.join("index.html")).unwrap(), "<h1>hello</h1>");

    // The network exists and Caddy is attached to it.
    let network = host.docker.with(|s| s.networks.get(&network_name(APP_A)).cloned()).unwrap();
    assert!(network.containers.contains(&CADDY.to_string()));

    // Static sites are probed at / by default, and the route is live.
    let status = host.runtime.cached_status(APP_A).unwrap();
    assert_eq!(status.state, "running");
    assert_eq!(status.health.as_deref(), Some("healthy"));
    assert!(host.last_caddyfile().contains("site.example.com {\n\tencode zstd gzip"));
    assert!(host.last_caddyfile().contains(&format!("reverse_proxy {}:8080", container_name(APP_A))));
    assert_eq!(host.caddy.loads.lock().unwrap().len(), 1);
    assert!(host.config.caddy_root.join("Caddyfile").exists());

    let result = job.result.unwrap();
    assert_eq!(result.deployment.unwrap().action, "deploy");
}

#[tokio::test]
async fn reapplying_the_same_spec_changes_nothing() {
    let host = Host::new().await;
    let release = host.static_release(APP_A).await;
    host.apply(APP_A, static_spec(&release.id)).await;
    let creates = host.docker.calls().iter().filter(|c| c.starts_with("create dendrophylax-")).count();

    let (revision, job) = host.apply(APP_A, static_spec(&release.id)).await;
    assert_eq!(revision.revision, 2);
    assert_eq!(job.status, JobStatus::Succeeded);
    assert_eq!(job.result.unwrap().deployment.unwrap().action, "noop");
    let after = host.docker.calls().iter().filter(|c| c.starts_with("create dendrophylax-")).count();
    assert_eq!(creates, after);
    // Unchanged routes are not reloaded.
    assert_eq!(host.caddy.loads.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn pulls_private_images_with_credentials_and_mounts_data_and_secrets() {
    let token_dir = std::env::temp_dir().join(format!("dph-token-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&token_dir).unwrap();
    fs::write(token_dir.join("ghcr"), "ghp_secret\n").unwrap();
    let token = token_dir.join("ghcr");
    let host = Host::with_config(|c| {
        c.ghcr_username = Some("vysciera".into());
        c.ghcr_token_file = Some(token);
    })
    .await;
    let digest = format!("sha256:{}", "a".repeat(64));
    let image = "ghcr.io/vysciera/flowerpress:1.0";
    let pinned = format!("{image}@{digest}");
    host.docker.add_remote_image(&pinned);
    let release = host.releases.create_image(APP_A, image, Some(digest), Some("1.0".into()), None).await.unwrap();
    host.store.set_secret(APP_A.into(), "DB_PASSWORD".into(), "hunter2".into()).await.unwrap();

    let spec = container_spec(&release.id, json!({
        "services": [{
            "name": "web", "persistent_path": "/data", "routed": true,
            "env": [{"name": "MODE", "value": "prod"}],
            "secrets": ["DB_PASSWORD"]
        }]
    }));
    let (_, job) = host.apply(APP_A, spec).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");

    let pulls = host.docker.with(|s| s.pulls.clone());
    assert_eq!(pulls.len(), 1);
    assert_eq!(pulls[0].0, pinned);
    let auth = pulls[0].1.clone().unwrap();
    assert_eq!((auth.username.as_str(), auth.password.as_str(), auth.server.as_str()), ("vysciera", "ghp_secret", "ghcr.io"));

    let container = host.docker.container(&container_name(APP_A)).unwrap();
    assert_eq!(container.spec.image, pinned);
    assert!(container.spec.env.contains(&"MODE=prod".to_string()));
    assert!(container.spec.env.contains(&"DB_PASSWORD_FILE=/run/secrets/db_password".to_string()));
    assert!(container.spec.env.contains(&"DENDROPHYLAX_PRIMARY_DOMAIN=press.example.com".to_string()));
    let data = host.data_dir(APP_A);
    assert_eq!(container.spec.binds[0], format!("{}:/data", data.display()));
    assert_eq!(fs::metadata(&data).unwrap().permissions().mode() & 0o777, 0o777);
    let secrets_bind = &container.spec.binds[1];
    assert!(secrets_bind.ends_with(":/run/secrets:ro"), "{secrets_bind}");
    let secrets_dir = secrets_bind.trim_end_matches(":/run/secrets:ro");
    let secret_file = std::path::Path::new(secrets_dir).join("db_password");
    assert_eq!(fs::read_to_string(&secret_file).unwrap(), "hunter2");
    assert_eq!(fs::metadata(&secret_file).unwrap().permissions().mode() & 0o777, 0o444);

    // The secret value is never in the job's history.
    let events = host.store.list_job_events(job.id, 0, 1000).await.unwrap();
    assert!(events.iter().all(|e| !e.message.contains("hunter2")));
    // The pulled image is recorded for cleanup.
    assert_eq!(host.store.list_images().await.unwrap(), vec![pinned]);
    fs::remove_dir_all(token_dir).unwrap();
}

#[tokio::test]
async fn a_failed_candidate_keeps_the_previous_runtime_and_restores_data() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    host.docker.add_image("app:2", &[]);
    host.docker.with(|s| s.unhealthy_images.insert("app:2".into()));
    let good = host.image_release(APP_A, "app:1").await;
    let bad = host.image_release(APP_A, "app:2").await;

    let (_, job) = host.apply(APP_A, container_spec(&good.id, json!({}))).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    fs::write(host.data_dir(APP_A).join("state"), "v1").unwrap();

    let (_, job) = host.apply(APP_A, container_spec(&bad.id, json!({}))).await;
    assert_eq!(job.status, JobStatus::Failed);
    let error = job.error.clone().unwrap();
    assert!(error.contains("health gate"), "{error}");
    assert!(error.contains("data restored from snap_"), "{error}");

    // The old container is back, running, and still the stable one.
    let stable = host.docker.container(&container_name(APP_A)).unwrap();
    assert_eq!(stable.spec.image, "app:1");
    assert!(stable.running);
    assert!(host.docker.container(&candidate_name(APP_A)).is_none());
    assert_eq!(fs::read_to_string(host.data_dir(APP_A).join("state")).unwrap(), "v1");
    let record = job.result.unwrap().deployment.unwrap();
    assert_eq!(record.action, "replace");
    assert_eq!(record.previous_revision, Some(1));
    // The candidate's logs were kept on the job.
    let events = host.store.list_job_events(job.id, 0, 1000).await.unwrap();
    assert!(events.iter().any(|e| e.stage == "candidate_logs"));

    // The same configuration is not retried by itself...
    let job = host.enqueue_and_run(reconcile(APP_A)).await;
    assert_eq!(job.status, JobStatus::Failed);
    assert!(job.error.unwrap().contains("paused"));
    // ...but an explicit retry tries again.
    let job = host
        .enqueue_and_run(NewJob::new(JobPayload::Reconcile { app_id: APP_A.into(), restore_snapshot: None, retry: true }))
        .await;
    assert!(job.error.unwrap().contains("health gate"));
}

#[tokio::test]
async fn a_healthy_candidate_replaces_the_runtime() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    host.docker.add_image("app:2", &[]);
    let one = host.image_release(APP_A, "app:1").await;
    let two = host.image_release(APP_A, "app:2").await;
    host.apply(APP_A, container_spec(&one.id, json!({}))).await;
    fs::write(host.data_dir(APP_A).join("state"), "v1").unwrap();

    let (_, job) = host.apply(APP_A, container_spec(&two.id, json!({}))).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let stable = host.docker.container(&container_name(APP_A)).unwrap();
    assert_eq!(stable.spec.image, "app:2");
    assert!(stable.running);
    assert!(host.docker.container(&previous_name(APP_A)).is_none());

    let record = job.result.unwrap().deployment.unwrap();
    assert_eq!(record.action, "replace");
    let snapshot = host.store.get_snapshot(APP_A.into(), record.snapshot_id.unwrap()).await.unwrap().unwrap();
    assert_eq!(snapshot.reason, "pre-deploy");
    assert_eq!(snapshot.revision, Some(1), "the snapshot holds revision 1's data");
    assert_eq!(snapshot.release_id, Some(one.id));
}

#[tokio::test]
async fn rollback_restores_the_earlier_revision_and_its_data() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    host.docker.add_image("app:2", &[]);
    let one = host.image_release(APP_A, "app:1").await;
    let two = host.image_release(APP_A, "app:2").await;
    host.apply(APP_A, container_spec(&one.id, json!({}))).await;
    fs::write(host.data_dir(APP_A).join("state"), "schema v1").unwrap();
    host.apply(APP_A, container_spec(&two.id, json!({}))).await;
    // Revision 2 migrates the data.
    fs::write(host.data_dir(APP_A).join("state"), "schema v2").unwrap();

    let snapshot = host.runtime.snapshot_for_revision(APP_A, 1).await.unwrap().unwrap();
    host.store.set_current_revision(APP_A.into(), 1).await.unwrap();
    let job = host
        .enqueue_and_run(NewJob::new(JobPayload::Reconcile {
            app_id: APP_A.into(),
            restore_snapshot: Some(snapshot.id.clone()),
            retry: true,
        }))
        .await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert_eq!(host.docker.container(&container_name(APP_A)).unwrap().spec.image, "app:1");
    assert_eq!(fs::read_to_string(host.data_dir(APP_A).join("state")).unwrap(), "schema v1");

    // Revision 2's data was kept, so rolling forward is possible.
    let kept = host.runtime.snapshot_for_revision(APP_A, 2).await.unwrap().unwrap();
    assert_eq!(kept.reason, "pre-rollback");
}

#[tokio::test]
async fn stopping_and_removing_are_explicit() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    host.apply(APP_A, container_spec(&release.id, json!({}))).await;
    fs::write(host.data_dir(APP_A).join("state"), "keep me").unwrap();

    let (_, job) = host.apply(APP_A, container_spec(&release.id, json!({"desired": "stopped"}))).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert!(!host.docker.container(&container_name(APP_A)).unwrap().running);
    assert!(host.last_caddyfile().contains("respond \"application unavailable\" 503"));

    // Another application is untouched by anything that happens to this one.
    let other = host.image_release(APP_B, "app:1").await;
    let mut spec = container_spec(&other.id, json!({}));
    spec["domains"] = json!([{"hostname": "other.example.com"}]);
    host.apply(APP_B, spec).await;

    let (_, job) = host.apply(APP_A, json!({"name": "gone", "desired": "absent", "services": [{"name": "web", "routed": true}]})).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert!(host.docker.container(&container_name(APP_A)).is_none());
    assert!(host.docker.with(|s| !s.networks.contains_key(&network_name(APP_A))));
    assert!(!host.last_caddyfile().contains("press.example.com"));
    // Data stays, with a snapshot taken before removal.
    assert_eq!(fs::read_to_string(host.data_dir(APP_A).join("state")).unwrap(), "keep me");
    assert!(host.store.list_snapshots(APP_A.into()).await.unwrap().iter().any(|s| s.reason == "pre-remove"));
    assert!(host.docker.container(&container_name(APP_B)).unwrap().running);
}

#[tokio::test]
async fn builds_source_releases_on_the_host() {
    let host = Host::new().await;
    let release = host.source_release(APP_A).await;
    let docker = host.docker.clone();
    *host.runner.on_success.lock().unwrap() = Some(Box::new(move |command| {
        let dendrophylax::process::Command::Build { tag, context, .. } = command;
        assert!(context.join("Dockerfile").exists());
        docker.add_image(tag, &["/data"]);
    }));
    let (_, job) = host.apply(APP_A, container_spec(&release.id, json!({}))).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let tag = dendrophylax::runtime::local_image(APP_A, &release.id);
    assert_eq!(host.docker.container(&container_name(APP_A)).unwrap().spec.image, tag);
    let events = host.store.list_job_events(job.id, 0, 1000).await.unwrap();
    assert!(events.iter().any(|e| e.stage == "building" && e.message.contains("FROM scratch")));
    assert_eq!(host.store.list_images().await.unwrap(), vec![tag]);
}

#[tokio::test]
async fn a_failed_build_fails_the_job_with_its_output() {
    let host = Host::new().await;
    let release = host.source_release(APP_A).await;
    *host.runner.fail_with.lock().unwrap() = Some("go: module not found".into());
    let (_, job) = host.apply(APP_A, container_spec(&release.id, json!({}))).await;
    assert_eq!(job.status, JobStatus::Failed);
    assert!(job.error.as_ref().unwrap().contains("go: module not found"), "{job:?}");
    assert_eq!(job.result.unwrap().deployment.unwrap().action, "build");
    assert!(host.docker.container(&container_name(APP_A)).is_none());
}

#[tokio::test]
async fn refuses_missing_secrets_and_unmanaged_volumes() {
    let host = Host::new().await;
    host.docker.add_image("db:1", &["/var/lib/db"]);
    let release = host.image_release(APP_A, "db:1").await;
    let spec = container_spec(&release.id, json!({
        "services": [{"name": "web", "persistent_path": "/data", "routed": true, "secrets": ["TOKEN"]}]
    }));
    let (_, job) = host.apply(APP_A, spec).await;
    assert!(job.error.unwrap().contains("secret TOKEN is not set"));

    let (_, job) = host.apply(APP_A, container_spec(&release.id, json!({}))).await;
    assert!(job.error.unwrap().contains("/var/lib/db"));
    assert!(host.docker.container(&container_name(APP_A)).is_none());
}

#[tokio::test]
async fn a_failed_pull_is_reported() {
    let host = Host::new().await;
    let release = host.image_release(APP_A, "ghcr.io/missing/app:1").await;
    let (_, job) = host.apply(APP_A, container_spec(&release.id, json!({}))).await;
    assert_eq!(job.status, JobStatus::Failed);
    assert!(job.error.unwrap().contains("manifest unknown"));
    assert_eq!(job.result.unwrap().deployment.unwrap().action, "pull");
}

#[tokio::test]
async fn an_interrupted_hand_off_is_recovered() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    host.apply(APP_A, container_spec(&release.id, json!({}))).await;
    // Simulate a crash between the two renames.
    host.docker.with(|s| {
        let stable = s.containers.remove(&container_name(APP_A)).unwrap();
        s.containers.insert(previous_name(APP_A), stable);
    });
    let job = host.enqueue_and_run(reconcile(APP_A)).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert!(host.docker.container(&container_name(APP_A)).unwrap().running);
    assert!(host.docker.container(&previous_name(APP_A)).is_none());
}
