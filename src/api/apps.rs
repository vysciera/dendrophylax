use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::domain::{
    job::JobPayload,
    spec::{ApplicationSpec, DesiredState},
};

use super::{AppState, ApiError, ApiResult, optional_json, require_app_id, required_json};

fn status_of(state: &AppState, app_id: &str) -> Value {
    state
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.cached_status(app_id))
        .map(|status| json!(status))
        .unwrap_or(Value::Null)
}

pub async fn list(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let apps = state.store.list_applications().await?;
    let items: Vec<Value> = apps
        .into_iter()
        .map(|app| {
            let status = status_of(&state, &app.id);
            json!({ "application": app, "status": status })
        })
        .collect();
    Ok(Json(json!({ "applications": items })))
}

pub async fn get(State(state): State<AppState>, Path(app_id): Path<String>) -> ApiResult<Json<Value>> {
    let app = state.application(&app_id).await?;
    Ok(Json(json!({ "application": app, "status": status_of(&state, &app_id) })))
}

/// Stores a new spec revision and queues a reconcile of this application.
pub async fn put_spec(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_app_id(&app_id)?;
    let spec: ApplicationSpec = required_json(&body)?;
    let runtime_kind = match &spec.release {
        Some(release_id) => {
            let release = state
                .store
                .get_release(release_id.clone())
                .await?
                .filter(|release| release.app_id == app_id)
                .ok_or_else(|| ApiError::unprocessable(format!("release {release_id} does not exist for {app_id}")))?;
            Some(release.source.runtime())
        }
        None => None,
    };
    spec.validate(runtime_kind).map_err(ApiError::unprocessable)?;
    if spec.desired == DesiredState::Absent && state.store.get_application(app_id.clone()).await?.is_none() {
        return Err(ApiError::not_found(format!("application {app_id} not found")));
    }

    let revision = state.store.save_spec(app_id.clone(), spec).await?;
    let (_, Json(queued)) = state
        .enqueue(JobPayload::Reconcile { app_id, restore_snapshot: None, retry: false })
        .await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "revision": revision, "job": queued["job"] }))))
}

pub async fn revisions(State(state): State<AppState>, Path(app_id): Path<String>) -> ApiResult<Json<Value>> {
    let app = state.application(&app_id).await?;
    let revisions = state.store.list_revisions(app_id).await?;
    Ok(Json(json!({ "current_revision": app.current_revision, "revisions": revisions })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollbackRequest {
    revision: i64,
    /// Restore the data snapshot that holds this revision's data. Default true.
    #[serde(default)]
    restore_data: Option<bool>,
}

/// Points the application back at an earlier revision (its release and
/// config) and restores the snapshot taken when it was last running.
pub async fn rollback(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let app = state.application(&app_id).await?;
    let request: RollbackRequest = required_json(&body)?;
    if request.revision == app.current_revision {
        return Err(ApiError::conflict(format!("revision {} is already current", request.revision)));
    }
    let target = state
        .store
        .get_revision(app_id.clone(), request.revision)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("revision {} not found", request.revision)))?;
    if let Some(release_id) = &target.spec.release
        && state.store.get_release(release_id.clone()).await?.is_none()
    {
        return Err(ApiError::unprocessable(format!("release {release_id} of that revision is gone")));
    }
    let snapshot = if request.restore_data.unwrap_or(true) {
        match &state.runtime {
            Some(runtime) => runtime
                .snapshot_for_revision(&app_id, request.revision)
                .await
                .map_err(|e| ApiError::internal(e.message))?,
            None => None,
        }
    } else {
        None
    };
    let revision = state.store.set_current_revision(app_id.clone(), request.revision).await?;
    let (_, Json(queued)) = state
        .enqueue(JobPayload::Reconcile {
            app_id,
            restore_snapshot: snapshot.as_ref().map(|s| s.id.clone()),
            retry: true,
        })
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "revision": revision, "snapshot": snapshot, "job": queued["job"] })),
    ))
}

/// Queues a reconcile, retrying even a configuration whose last deploy failed.
pub async fn reconcile(State(state): State<AppState>, Path(app_id): Path<String>) -> ApiResult<(StatusCode, Json<Value>)> {
    state.application(&app_id).await?;
    state
        .enqueue(JobPayload::Reconcile { app_id, restore_snapshot: None, retry: true })
        .await
}

pub async fn status(State(state): State<AppState>, Path(app_id): Path<String>) -> ApiResult<Json<Value>> {
    state.application(&app_id).await?;
    let status = state
        .runtime()?
        .app_status(&app_id)
        .await
        .map_err(|e| ApiError::internal(e.message))?;
    Ok(Json(json!(status)))
}

#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    tail: Option<usize>,
}

pub async fn logs(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> ApiResult<Json<Value>> {
    state.application(&app_id).await?;
    let logs = state
        .runtime()?
        .logs(&app_id, query.tail.unwrap_or(200).clamp(1, 2000))
        .await
        .map_err(|e| ApiError::internal(e.message))?;
    Ok(Json(json!({ "app_id": app_id, "logs": logs })))
}

pub async fn storage(State(state): State<AppState>, Path(app_id): Path<String>) -> ApiResult<Json<Value>> {
    state.application(&app_id).await?;
    let storage = state
        .runtime()?
        .storage(&app_id)
        .await
        .map_err(|e| ApiError::internal(e.message))?;
    Ok(Json(json!(storage)))
}

pub async fn restart(State(state): State<AppState>, Path(app_id): Path<String>) -> ApiResult<(StatusCode, Json<Value>)> {
    let app = state.application(&app_id).await?;
    if app.spec.desired != DesiredState::Running {
        return Err(ApiError::conflict("only a running application can be restarted"));
    }
    state.enqueue(JobPayload::Restart { app_id }).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRequest {
    #[serde(default)]
    reason: String,
}

pub async fn snapshot(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    state.application(&app_id).await?;
    let request: SnapshotRequest = optional_json(&body)?;
    state.enqueue(JobPayload::Snapshot { app_id, reason: request.reason }).await
}

pub async fn restore(
    State(state): State<AppState>,
    Path((app_id, snapshot_id)): Path<(String, String)>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    state.application(&app_id).await?;
    if state.store.get_snapshot(app_id.clone(), snapshot_id.clone()).await?.is_none() {
        return Err(ApiError::not_found(format!("snapshot {snapshot_id} not found")));
    }
    state.enqueue(JobPayload::Restore { app_id, snapshot_id }).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResetRequest {
    #[serde(default)]
    snapshot_first: bool,
}

pub async fn reset_data(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    state.application(&app_id).await?;
    let request: ResetRequest = optional_json(&body)?;
    state
        .enqueue(JobPayload::ResetData { app_id, snapshot_first: request.snapshot_first })
        .await
}
