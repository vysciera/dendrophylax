use axum::{Json, extract::State, http::StatusCode};
use serde_json::{Value, json};

use super::{ApiError, ApiResult, AppState};

fn backup_settings(state: &AppState) -> ApiResult<&(std::path::PathBuf, usize)> {
    state
        .backups
        .as_ref()
        .ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "backups are not configured"))
}

pub async fn list_backups(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let (dir, retention) = backup_settings(&state)?;
    Ok(Json(json!({ "backups": crate::backup::list(dir), "retention": retention })))
}

/// Takes a database backup now. The secret key is not part of it.
pub async fn create_backup(State(state): State<AppState>) -> ApiResult<(StatusCode, Json<Value>)> {
    let (dir, retention) = backup_settings(&state)?;
    let backup = crate::backup::create(&state.store, dir, *retention)
        .await
        .map_err(ApiError::internal)?;
    Ok((StatusCode::CREATED, Json(json!({ "backup": backup }))))
}

/// Daemon health: the database, the job queue, and the host's view of Docker.
pub async fn status(State(state): State<AppState>) -> Json<Value> {
    let database = match state.store.ping().await {
        Ok(()) => "ok".to_string(),
        Err(error) => error.to_string(),
    };
    let jobs = state.store.job_counts().await.ok();
    let host = match &state.runtime {
        Some(runtime) => runtime.health().await,
        None => Value::Null,
    };
    let healthy = database == "ok" && host.get("error").is_none_or(Value::is_null);
    Json(json!({
        "name": "dendrophylax",
        "version": env!("CARGO_PKG_VERSION"),
        "status": if healthy { "ok" } else { "degraded" },
        "database": database,
        "jobs": jobs,
        "host": host,
        "management_hostname": state.management_hostname(),
    }))
}
