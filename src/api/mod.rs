//! The HTTP API served on the Unix socket. Everything Cypress shows comes
//! from here; Dendrophylax holds the state.

mod apps;
mod error;
mod jobs;
mod releases;
mod secrets;
mod status;

pub use error::{ApiError, ApiResult};

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    http::StatusCode,
    routing::{get, post, put},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{
    domain::{
        job::{JobPayload, NewJob},
        spec::valid_app_id,
    },
    releases::Releases,
    runtime::Runtime,
    storage::{Application, Store},
    worker::JobControl,
};

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub control: Arc<JobControl>,
    pub runtime: Option<Arc<Runtime>>,
    pub releases: Option<Arc<Releases>>,
    pub max_upload_bytes: u64,
    /// Where `POST /v1/backups` writes, and how many it keeps.
    pub backups: Option<(std::path::PathBuf, usize)>,
}

impl AppState {
    /// State without a host runtime: jobs and specs only.
    pub fn new(store: Arc<Store>, control: Arc<JobControl>) -> Self {
        Self {
            store,
            control,
            runtime: None,
            releases: None,
            max_upload_bytes: 256 << 20,
            backups: None,
        }
    }

    pub fn with_backups(mut self, dir: std::path::PathBuf, retention: usize) -> Self {
        self.backups = Some((dir, retention));
        self
    }

    /// The management hostname app domains must stay clear of.
    pub(crate) fn management_hostname(&self) -> Option<&str> {
        self.runtime.as_ref().map(|r| r.settings.management.hostname.as_str())
    }

    pub fn with_host(mut self, runtime: Arc<Runtime>, releases: Arc<Releases>) -> Self {
        self.runtime = Some(runtime);
        self.releases = Some(releases);
        self
    }

    pub fn with_max_upload(mut self, bytes: u64) -> Self {
        self.max_upload_bytes = bytes;
        self
    }

    pub(crate) fn runtime(&self) -> ApiResult<&Arc<Runtime>> {
        self.runtime
            .as_ref()
            .ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "host runtime is not available"))
    }

    pub(crate) fn releases(&self) -> ApiResult<&Arc<Releases>> {
        self.releases
            .as_ref()
            .ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "release storage is not available"))
    }

    /// Queues a job, wakes the workers, and answers `202 {"job": ...}`.
    pub async fn enqueue(&self, payload: JobPayload) -> ApiResult<(StatusCode, Json<Value>)> {
        let queued = self.store.enqueue_job(NewJob::new(payload)).await?;
        self.control.wake();
        Ok((StatusCode::ACCEPTED, Json(json!({ "job": queued.job, "created": queued.created }))))
    }

    pub(crate) async fn application(&self, app_id: &str) -> ApiResult<Application> {
        require_app_id(app_id)?;
        self.store
            .get_application(app_id.to_string())
            .await?
            .ok_or_else(|| ApiError::not_found(format!("application {app_id} not found")))
    }
}

pub(crate) fn require_app_id(app_id: &str) -> ApiResult<()> {
    if valid_app_id(app_id) {
        Ok(())
    } else {
        Err(ApiError::not_found(format!("application {app_id} not found")))
    }
}

/// Parses an optional JSON body: empty means the type's default.
pub(crate) fn optional_json<T: DeserializeOwned + Default>(body: &Bytes) -> ApiResult<T> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(body).map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))
}

pub(crate) fn required_json<T: DeserializeOwned>(body: &Bytes) -> ApiResult<T> {
    serde_json::from_slice(body).map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/status", get(status::status))
        .route("/v1/jobs", get(jobs::list))
        .route("/v1/jobs/{id}", get(jobs::get))
        .route("/v1/jobs/{id}/events", get(jobs::events))
        .route("/v1/jobs/{id}/cancel", post(jobs::cancel))
        .route("/v1/cleanup", post(jobs::cleanup))
        .route("/v1/applications", get(apps::list))
        .route("/v1/applications/{id}", get(apps::get).put(apps::put_spec))
        .route("/v1/applications/{id}/revisions", get(apps::revisions))
        .route("/v1/applications/{id}/rollback", post(apps::rollback))
        .route("/v1/applications/{id}/clone", post(apps::clone))
        .route("/v1/backups", get(status::list_backups).post(status::create_backup))
        .route("/v1/applications/{id}/reconcile", post(apps::reconcile))
        .route("/v1/applications/{id}/status", get(apps::status))
        .route("/v1/applications/{id}/logs", get(apps::logs))
        .route("/v1/applications/{id}/storage", get(apps::storage))
        .route("/v1/applications/{id}/restart", post(apps::restart))
        .route("/v1/applications/{id}/snapshots", post(apps::snapshot))
        .route("/v1/applications/{id}/snapshots/{snapshot}/restore", post(apps::restore))
        .route("/v1/applications/{id}/data/reset", post(apps::reset_data))
        .route("/v1/applications/{id}/jobs", get(jobs::list_for_app))
        .route("/v1/applications/{id}/releases", get(releases::list))
        .route("/v1/applications/{id}/releases/image", post(releases::create_image))
        .route("/v1/applications/{id}/releases/archive", post(releases::upload_archive))
        .route("/v1/applications/{id}/releases/{release}", axum::routing::delete(releases::delete))
        .route("/v1/applications/{id}/secrets", get(secrets::list))
        .route("/v1/applications/{id}/secrets/{name}", put(secrets::set).delete(secrets::delete))
        .fallback(|| async { ApiError::not_found("no such endpoint") })
        .with_state(state)
}
