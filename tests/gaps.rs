//! The gaps the Cypress review found: management hostname, secret env vars,
//! encryption at rest, lost updates, metadata, clone, release delete, backups.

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
    domain::job::JobStatus,
    runtime::container_name,
    secretbox::SecretBox,
    storage::Store,
    worker::JobControl,
};
use serde_json::{Value, json};
use tower::ServiceExt;

fn app(host: &Host) -> Router {
    api::router(
        AppState::new(Arc::clone(&host.store), JobControl::new())
            .with_host(Arc::clone(&host.runtime), Arc::clone(&host.releases))
            .with_backups(host.dir.join("backups"), 2),
    )
}

async fn call(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)], body: Value) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    let body = if body.is_null() { Body::empty() } else { Body::from(body.to_string()) };
    let response = app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn app_domains_cannot_use_the_management_hostname() {
    let host = Host::new().await;
    let app = app(&host);
    let release = host.image_release(APP_A, "app:1").await;
    for hostname in ["apps.localhost", "x.apps.localhost"] {
        let mut spec = container_spec(&release.id, json!({}));
        spec["domains"] = json!([{"hostname": hostname}]);
        let (status, body) = call(&app, "PUT", &format!("/v1/applications/{APP_A}"), &[], spec).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{hostname}: {body}");
    }
    let (_, body) = call(&app, "GET", "/v1/status", &[], Value::Null).await;
    assert_eq!(body["management_hostname"], "apps.localhost");
}

#[tokio::test]
async fn secrets_can_be_environment_variables() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    host.store.set_secret(APP_A.into(), "SESSION_SECRET".into(), "s3cret".into()).await.unwrap();
    let spec = container_spec(&release.id, json!({
        "services": [{"name": "web", "persistent_path": "/data", "routed": true, "secret_env": ["SESSION_SECRET"]}]
    }));
    let (_, job) = host.apply(APP_A, spec).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let container = host.docker.container(&container_name(APP_A)).unwrap();
    assert!(container.spec.env.contains(&"SESSION_SECRET=s3cret".to_string()));
    assert_eq!(container.spec.binds.len(), 1, "no secret files to mount");
}

#[tokio::test]
async fn secrets_are_encrypted_at_rest_and_old_ones_migrate() {
    let dir = std::env::temp_dir().join(format!("dph-enc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.db");
    {
        let plain = Store::local(&path).await.unwrap();
        plain.set_secret(APP_A.into(), "OLD".into(), "legacy".into()).await.unwrap();
    }
    let secret_box = SecretBox::from_key([5; 32]);
    let (store, migrated) = Store::local_encrypted(&path, secret_box.clone()).await.unwrap();
    assert_eq!(migrated, 1);
    store.set_secret(APP_A.into(), "NEW".into(), "fresh".into()).await.unwrap();
    let mut values = store.secret_values(APP_A.into()).await.unwrap();
    values.sort();
    assert_eq!(values, vec![("NEW".into(), "fresh".into()), ("OLD".into(), "legacy".into())]);
    drop(store);

    // Nothing readable on disk, and a store without the key refuses to guess.
    let raw = std::fs::read(&path).unwrap();
    let wal = std::fs::read(dir.join("state.db-wal")).unwrap_or_default();
    for bytes in [raw, wal] {
        assert!(!bytes.windows(5).any(|w| w == b"fresh"));
        assert!(!bytes.windows(6).any(|w| w == b"legacy"));
    }
    let keyless = Store::local(&path).await.unwrap();
    assert!(keyless.secret_values(APP_A.into()).await.is_err());
    let other_key = Store::local(&path).await.unwrap().with_secret_box(SecretBox::from_key([6; 32]));
    assert!(other_key.secret_values(APP_A.into()).await.is_err());

    // Copies are re-encrypted for their new application.
    let store = Store::local(&path).await.unwrap().with_secret_box(secret_box);
    assert_eq!(store.copy_secrets(APP_A.into(), APP_B.into()).await.unwrap(), 2);
    assert_eq!(store.secret_values(APP_B.into()).await.unwrap().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn spec_edits_can_require_the_revision_they_read() {
    let host = Host::new().await;
    let app = app(&host);
    let release = host.image_release(APP_A, "app:1").await;
    let spec = container_spec(&release.id, json!({}));
    let uri = format!("/v1/applications/{APP_A}");
    let (status, _) = call(&app, "PUT", &uri, &[("if-match", "\"0\"")], spec.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, _) = call(&app, "PUT", &uri, &[("if-match", "0")], spec.clone()).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "it exists now");
    let (status, _) = call(&app, "PUT", &uri, &[("if-match", "1")], spec.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, body) = call(&app, "PUT", &uri, &[("if-match", "1")], spec).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(body["error"].as_str().unwrap().contains("current revision is 2"));
}

#[tokio::test]
async fn slugs_are_unique_among_live_applications() {
    let host = Host::new().await;
    let app = app(&host);
    let a = host.image_release(APP_A, "app:1").await;
    let b = host.image_release(APP_B, "app:1").await;
    let mut spec = container_spec(&a.id, json!({"slug": "press", "description": "the press"}));
    call(&app, "PUT", &format!("/v1/applications/{APP_A}"), &[], spec.clone()).await;
    spec["release"] = json!(b.id);
    spec["domains"] = json!([{"hostname": "b.example.com"}]);
    let (status, body) = call(&app, "PUT", &format!("/v1/applications/{APP_B}"), &[], spec).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (_, body) = call(&app, "GET", &format!("/v1/applications/{APP_A}"), &[], Value::Null).await;
    assert_eq!(body["application"]["spec"]["description"], "the press");
}

#[tokio::test]
async fn clone_copies_spec_release_and_secrets_but_not_data() {
    let host = Host::new().await;
    let app = app(&host);
    let release = host.static_release(APP_A).await;
    let mut spec = static_spec(&release.id);
    spec["slug"] = json!("site");
    host.apply(APP_A, spec).await;
    host.store.set_secret(APP_A.into(), "TOKEN".into(), "t".into()).await.unwrap();

    let (status, body) = call(&app, "POST", &format!("/v1/applications/{APP_A}/clone"), &[], json!({
        "app_id": APP_B, "name": "Site copy", "slug": "site-copy",
        "domains": [{"hostname": "copy.example.com", "primary": true}]
    })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_ne!(body["release"]["id"], json!(release.id));
    let job = host.run().await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert!(host.docker.container(&container_name(APP_B)).unwrap().running);
    let copied = body["release"]["id"].as_str().unwrap();
    let site = host.config.data_root.join(format!("releases/{APP_B}/{copied}/site/index.html"));
    assert_eq!(std::fs::read_to_string(site).unwrap(), "<h1>hello</h1>");
    assert_eq!(host.store.secret_values(APP_B.into()).await.unwrap().len(), 1);
    assert!(host.last_caddyfile().contains("copy.example.com {"));

    let (status, _) = call(&app, "POST", &format!("/v1/applications/{APP_A}/clone"), &[], json!({"app_id": APP_B, "name": "again"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn releases_in_use_cannot_be_deleted() {
    let host = Host::new().await;
    let app = app(&host);
    let used = host.static_release(APP_A).await;
    let spare = host.static_release(APP_A).await;
    host.apply(APP_A, static_spec(&used.id)).await;
    let (status, _) = call(&app, "DELETE", &format!("/v1/applications/{APP_A}/releases/{}", used.id), &[], Value::Null).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(&app, "DELETE", &format!("/v1/applications/{APP_A}/releases/{}", spare.id), &[], Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(host.store.get_release(spare.id.clone()).await.unwrap().is_none());
    assert!(!host.config.data_root.join(format!("releases/{APP_A}/{}", spare.id)).exists());
    let (status, _) = call(&app, "DELETE", &format!("/v1/applications/{APP_B}/releases/{}", used.id), &[], Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "belongs to another app");
}

#[tokio::test]
async fn backups_through_the_api() {
    let host = Host::new().await;
    let app = app(&host);
    for _ in 0..3 {
        let (status, body) = call(&app, "POST", "/v1/backups", &[], Value::Null).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (_, body) = call(&app, "GET", "/v1/backups", &[], Value::Null).await;
    let backups = body["backups"].as_array().unwrap();
    assert_eq!(backups.len(), 2);
    dendrophylax::backup::verify(std::path::Path::new(backups[0]["path"].as_str().unwrap())).unwrap();
}
