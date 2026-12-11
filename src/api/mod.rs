//! The HTTP API served on the Unix socket.

mod error;
mod jobs;
mod status;

pub use error::{ApiError, ApiResult};

use std::{future::Future, pin::Pin, sync::Arc};

use axum::{
    Json, Router,
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::{
    domain::{job::{JobPayload, NewJob}, spec::valid_app_id},
    storage::Store,
    worker::JobControl,
};

/// Read-only views of the host that the API needs beyond the store.
pub trait HostView: Send + Sync + 'static {
    fn health(&self) -> Pin<Box<dyn Future<Output = Value> + Send + '_>>;
}

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub control: Arc<JobControl>,
    pub host: Option<Arc<dyn HostView>>,
}

impl AppState {
    pub fn new(store: Arc<Store>, control: Arc<JobControl>) -> Self {
        Self { store, control, host: None }
    }

    /// Queues a job, wakes the workers, and answers `202 {"job": ...}`.
    pub async fn enqueue(&self, payload: JobPayload) -> ApiResult<(StatusCode, Json<Value>)> {
        let queued = self.store.enqueue_job(NewJob::new(payload)).await?;
        self.control.wake();
        Ok((StatusCode::ACCEPTED, Json(json!({ "job": queued.job, "created": queued.created }))))
    }
}

pub(crate) fn require_app_id(app_id: &str) -> ApiResult<()> {
    if valid_app_id(app_id) {
        Ok(())
    } else {
        Err(ApiError::not_found(format!("application {app_id} not found")))
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/status", get(status::status))
        .route("/v1/jobs", get(jobs::list))
        .route("/v1/jobs/{id}", get(jobs::get))
        .route("/v1/jobs/{id}/events", get(jobs::events))
        .route("/v1/jobs/{id}/cancel", post(jobs::cancel))
        .route("/v1/cleanup", post(jobs::cleanup))
        .route("/v1/applications/{id}/jobs", get(jobs::list_for_app))
        .fallback(|| async { ApiError::not_found("no such endpoint") })
        .with_state(state)
}
