mod common;

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use common::*;
use dendrophylax::{
    api::{self, AppState},
    archive::build_zip,
    domain::job::JobStatus,
    util::sha256::digest_hex,
    worker::JobControl,
};
use serde_json::{Value, json};
use tower::ServiceExt;

fn app(host: &Host) -> Router {
    api::router(
        AppState::new(Arc::clone(&host.store), JobControl::new())
            .with_host(Arc::clone(&host.runtime), Arc::clone(&host.releases))
            .with_max_upload(10_000),
    )
}

async fn call(app: &Router, method: &str, uri: &str, body: Body) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(Request::builder().method(method).uri(uri).body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn json_body(value: Value) -> Body {
    Body::from(value.to_string())
}

async fn upload_static(app: &Router) -> String {
    let zip = build_zip(&[("index.html", b"<p>hi</p>", 0o100644)]);
    let uri = format!("/v1/applications/{APP_A}/releases/archive?kind=static&sha256={}&version=2.1", digest_hex(&zip));
    let (status, body) = call(app, "POST", &uri, Body::from(zip)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["release"]["kind"], "static");
    assert_eq!(body["release"]["version"], "2.1");
    body["release"]["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn uploads_are_checked_against_their_digest_and_limits() {
    let host = Host::new().await;
    let app = app(&host);
    let zip = build_zip(&[("index.html", b"x", 0o100644)]);
    let wrong = "0".repeat(64);
    let (status, body) = call(&app, "POST", &format!("/v1/applications/{APP_A}/releases/archive?kind=static&sha256={wrong}"), Body::from(zip.clone())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"].as_str().unwrap().contains("does not match"));

    let big = vec![0u8; 20_000];
    let (status, _) = call(&app, "POST", &format!("/v1/applications/{APP_A}/releases/archive?kind=static&sha256={wrong}"), Body::from(big)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    let no_index = build_zip(&[("readme.txt", b"x", 0o100644)]);
    let uri = format!("/v1/applications/{APP_A}/releases/archive?kind=static&sha256={}", digest_hex(&no_index));
    let (status, body) = call(&app, "POST", &uri, Body::from(no_index)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"].as_str().unwrap().contains("index.html"));

    // Nothing is left in staging.
    let staging = host.config.data_root.join("staging");
    assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
}

#[tokio::test]
async fn specs_are_validated_stored_as_revisions_and_reconciled() {
    let host = Host::new().await;
    let app = app(&host);
    let release = upload_static(&app).await;

    let (status, body) = call(&app, "PUT", &format!("/v1/applications/{APP_A}"), json_body(json!({"name": "x"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let mut bad = static_spec(&release);
    bad["services"][0]["persistent_path"] = json!("/data");
    let (status, body) = call(&app, "PUT", &format!("/v1/applications/{APP_A}"), json_body(bad)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"].as_str().unwrap().contains("static"));

    let foreign = static_spec("rel_ffffffffffffffffffffffff");
    let (status, _) = call(&app, "PUT", &format!("/v1/applications/{APP_A}"), json_body(foreign)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, body) = call(&app, "PUT", &format!("/v1/applications/{APP_A}"), json_body(static_spec(&release))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["revision"]["revision"], 1);
    assert_eq!(body["job"]["payload"]["kind"], "reconcile");
    let job = host.run().await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");

    let (_, body) = call(&app, "GET", &format!("/v1/applications/{APP_A}"), Body::empty()).await;
    assert_eq!(body["application"]["current_revision"], 1);
    assert_eq!(body["status"]["state"], "running");
    let (_, body) = call(&app, "GET", "/v1/applications", Body::empty()).await;
    assert_eq!(body["applications"].as_array().unwrap().len(), 1);
    let (status, body) = call(&app, "GET", &format!("/v1/applications/{APP_A}/status"), Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["state"], "running");
    let (_, body) = call(&app, "GET", &format!("/v1/applications/{APP_A}/logs?tail=5"), Body::empty()).await;
    assert!(body["logs"].as_str().unwrap().contains("log line"));

    // A domain already routed elsewhere is refused.
    let (status, body) = call(&app, "PUT", &format!("/v1/applications/{APP_B}"), json_body(json!({
        "name": "b", "desired": "absent", "services": [{"name": "web", "routed": true}]
    }))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "absent for an unknown app: {body}");
    let release_b = host.image_release(APP_B, "app:1").await;
    let mut clash = container_spec(&release_b.id, json!({}));
    clash["domains"] = json!([{"hostname": "SITE.example.com"}]);
    let (status, body) = call(&app, "PUT", &format!("/v1/applications/{APP_B}"), json_body(clash)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, _) = call(&app, "GET", "/v1/applications/app_nope", Body::empty()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn secrets_are_write_only_and_redeploy_their_users() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let app = app(&host);
    let (status, _) = call(&app, "PUT", &format!("/v1/applications/{APP_A}/secrets/lower"), json_body(json!({"value": "x"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = call(&app, "PUT", &format!("/v1/applications/{APP_A}/secrets/TOKEN"), json_body(json!({"value": "s3cret"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["job"].is_null());

    let release = host.image_release(APP_A, "app:1").await;
    let spec = container_spec(&release.id, json!({
        "services": [{"name": "web", "persistent_path": "/data", "routed": true, "secrets": ["TOKEN"]}]
    }));
    call(&app, "PUT", &format!("/v1/applications/{APP_A}"), json_body(spec)).await;
    assert_eq!(host.run().await.status, JobStatus::Succeeded);

    let (_, body) = call(&app, "GET", &format!("/v1/applications/{APP_A}/secrets"), Body::empty()).await;
    assert_eq!(body["secrets"][0]["name"], "TOKEN");
    assert!(!body.to_string().contains("s3cret"));

    // Changing a secret in use queues a reconcile, which redeploys.
    let (_, body) = call(&app, "PUT", &format!("/v1/applications/{APP_A}/secrets/TOKEN"), json_body(json!({"value": "rotated"}))).await;
    assert_eq!(body["job"]["payload"]["kind"], "reconcile");
    let job = host.run().await;
    assert_eq!(job.result.unwrap().deployment.unwrap().action, "replace");

    let (status, _) = call(&app, "DELETE", &format!("/v1/applications/{APP_A}/secrets/TOKEN"), Body::empty()).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn rollback_and_commands_through_the_api() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    host.docker.add_image("app:2", &[]);
    let app = app(&host);
    let (_, body) = call(&app, "POST", &format!("/v1/applications/{APP_A}/releases/image"), json_body(json!({"image": "app:1"}))).await;
    let one = body["release"]["id"].as_str().unwrap().to_string();
    let (_, body) = call(&app, "POST", &format!("/v1/applications/{APP_A}/releases/image"), json_body(json!({"image": "app:2"}))).await;
    let two = body["release"]["id"].as_str().unwrap().to_string();
    let (status, _) = call(&app, "POST", &format!("/v1/applications/{APP_A}/releases/image"), json_body(json!({"image": "a b"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    call(&app, "PUT", &format!("/v1/applications/{APP_A}"), json_body(container_spec(&one, json!({})))).await;
    host.run().await;
    std::fs::write(host.data_dir(APP_A).join("state"), "v1").unwrap();
    call(&app, "PUT", &format!("/v1/applications/{APP_A}"), json_body(container_spec(&two, json!({})))).await;
    host.run().await;
    std::fs::write(host.data_dir(APP_A).join("state"), "v2").unwrap();

    let (_, body) = call(&app, "GET", &format!("/v1/applications/{APP_A}/revisions"), Body::empty()).await;
    assert_eq!(body["current_revision"], 2);
    assert_eq!(body["revisions"].as_array().unwrap().len(), 2);

    let (status, body) = call(&app, "POST", &format!("/v1/applications/{APP_A}/rollback"), json_body(json!({"revision": 1}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["snapshot"]["revision"], 1);
    let job = host.run().await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert_eq!(std::fs::read_to_string(host.data_dir(APP_A).join("state")).unwrap(), "v1");
    let (status, _) = call(&app, "POST", &format!("/v1/applications/{APP_A}/rollback"), json_body(json!({"revision": 1}))).await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, body) = call(&app, "POST", &format!("/v1/applications/{APP_A}/snapshots"), Body::empty()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    // One command at a time per application.
    let (status, _) = call(&app, "POST", &format!("/v1/applications/{APP_A}/restart"), Body::empty()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let job = host.run().await;
    let snapshot = job.result.unwrap().snapshot.unwrap();

    let (status, _) = call(&app, "POST", &format!("/v1/applications/{APP_A}/snapshots/snap_nope/restore"), Body::empty()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&app, "POST", &format!("/v1/applications/{APP_A}/snapshots/{}/restore", snapshot.id), Body::empty()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(host.run().await.status, JobStatus::Succeeded);

    let (status, _) = call(&app, "POST", &format!("/v1/applications/{APP_A}/data/reset"), json_body(json!({"snapshot_first": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(host.run().await.status, JobStatus::Succeeded);

    let (_, body) = call(&app, "GET", &format!("/v1/applications/{APP_A}/storage"), Body::empty()).await;
    assert_eq!(body["data_bytes"], 0);
    assert!(!body["snapshots"].as_array().unwrap().is_empty());

    let (status, _) = call(&app, "POST", &format!("/v1/applications/{APP_A}/reconcile"), Body::empty()).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let (_, body) = call(&app, "GET", "/v1/status", Body::empty()).await;
    assert_eq!(body["status"], "ok");
    assert_eq!(body["host"]["docker"]["pinned_api"], "1.44");
}
