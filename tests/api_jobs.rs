mod common;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use common::*;
use dendrophylax::{
    api::{self, AppState},
    worker::JobControl,
};
use serde_json::Value;
use tower::ServiceExt;

async fn call(app: &Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(Request::builder().method(method).uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn status_reports_healthy_database() {
    let app = api::router(AppState::new(store().await, JobControl::new()));
    let (status, body) = call(&app, "GET", "/v1/status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "dendrophylax");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["database"], "ok");
    assert_eq!(body["jobs"]["queued"], 0);
}

#[tokio::test]
async fn cleanup_jobs_are_queued_listed_and_cancelled() {
    let store = store().await;
    let app = api::router(AppState::new(store, JobControl::new()));

    let (status, body) = call(&app, "POST", "/v1/cleanup").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let id = body["job"]["id"].as_str().unwrap().to_string();
    assert_eq!(body["job"]["payload"]["kind"], "cleanup");

    let (status, body) = call(&app, "POST", "/v1/cleanup").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (_, body) = call(&app, "GET", "/v1/jobs").await;
    assert_eq!(body["jobs"].as_array().unwrap().len(), 1);

    let (_, body) = call(&app, "GET", &format!("/v1/jobs/{id}/events")).await;
    assert_eq!(body["events"][0]["stage"], "queued");

    let (status, body) = call(&app, "POST", &format!("/v1/jobs/{id}/cancel")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["job"]["status"], "cancelled");

    let (status, _) = call(&app, "POST", &format!("/v1/jobs/{id}/cancel")).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn unknown_jobs_and_endpoints_are_404_json() {
    let app = api::router(AppState::new(store().await, JobControl::new()));
    let (status, body) = call(&app, "GET", "/v1/jobs/not-a-uuid").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body["error"].is_string());
    let (status, body) = call(&app, "GET", "/v1/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "no such endpoint");
}
