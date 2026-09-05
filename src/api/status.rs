use axum::{Json, extract::State, http::StatusCode};

use super::AppState;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    name: &'static str,
    status: &'static str,
    database: &'static str,
}

pub async fn status(State(state): State<AppState>) -> Result<Json<StatusResponse>, StatusCode> {
    state
        .store
        .ping()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    Ok(Json(StatusResponse {
        name: "dendrophylax",
        status: "ok",
        database: "ok",
    }))
}
