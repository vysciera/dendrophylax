use axum::{Json, extract::State};
use serde_json::{Value, json};

use super::AppState;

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
    }))
}
