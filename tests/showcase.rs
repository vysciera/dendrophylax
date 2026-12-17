//! Showcased applications, and the way from an application to Cypress.

mod common;

use std::sync::Arc;

use axum::{body::Body, http::{Request, StatusCode}};
use common::*;
use dendrophylax::{
    api::{AppState, router},
    domain::{job::JobStatus, spec::ApplicationSpec},
    runtime::{container_name, network_name},
    worker::JobControl,
};
use serde_json::{Value, json};
use tower::ServiceExt;

#[tokio::test]
async fn showcasing_changes_only_what_others_are_told() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    let (_, job) = host.apply(APP_A, container_spec(&release.id, json!({"slug": "press"}))).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let before = host.docker.container(&container_name(APP_A)).unwrap().id;

    let (revision, job) = host.apply(APP_A, container_spec(&release.id, json!({"slug": "press", "showcase": true}))).await;
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert_eq!(job.result.unwrap().deployment.unwrap().action, "noop");
    assert!(revision.spec.showcase);
    assert_eq!(host.docker.container(&container_name(APP_A)).unwrap().id, before);
}

#[test]
fn it_needs_a_slug_and_is_off_unless_said() {
    let spec = |extra: Value| -> ApplicationSpec {
        serde_json::from_value(container_spec("rel_0123456789abcdef01234567", extra)).unwrap()
    };
    assert!(spec(json!({"showcase": true})).validate(None).is_err());
    spec(json!({"showcase": true, "slug": "press"})).validate(None).unwrap();
    let quiet = spec(json!({}));
    assert!(!quiet.showcase);
    // Stored specs, and the fingerprints of what runs, stay as they were.
    assert!(!serde_json::to_string(&quiet).unwrap().contains("showcase"));
}

#[tokio::test]
async fn a_clone_is_not_showcased() {
    let host = Host::new().await;
    host.docker.add_image("app:1", &[]);
    let release = host.image_release(APP_A, "app:1").await;
    host.apply(APP_A, container_spec(&release.id, json!({"slug": "press", "showcase": true}))).await;
    let app = router(
        AppState::new(Arc::clone(&host.store), JobControl::new())
            .with_host(Arc::clone(&host.runtime), Arc::clone(&host.releases)),
    );
    let request = Request::builder()
        .method("POST")
        .uri(format!("/v1/applications/{APP_A}/clone"))
        .header("content-type", "application/json")
        .body(Body::from(json!({"app_id": APP_B, "name": "copy"}).to_string()))
        .unwrap();
    assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::ACCEPTED);
    let clone = host.store.get_application(APP_B.into()).await.unwrap().unwrap();
    assert!(!clone.spec.showcase);
}

#[tokio::test]
async fn caddy_answers_to_the_management_hostname_beside_every_application() {
    let host = Host::with_config(|config| config.management_hostname = "apps.example.com".into()).await;
    let release = host.static_release(APP_A).await;
    host.apply(APP_A, static_spec(&release.id)).await;
    let expected = format!("network connect {} {CADDY} as apps.example.com", network_name(APP_A));
    assert!(host.docker.calls().contains(&expected), "{:?}", host.docker.calls());
}
