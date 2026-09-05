use std::sync::Arc;

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};

use dendrophylax::{api, storage::Store};
use serde_json::Value;
use tower::ServiceExt;

#[tokio::test]
async fn status_reports_healthy_database() {
    let store = Arc::new(
        Store::memory()
            .await
            .expect("failed to create test database"),
    );

    let app = api::router(store);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/v1/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();

    let body: Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(body["name"], "dendrophylax");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["database"], "ok");
}
