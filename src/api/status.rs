use axum::{
    extract::State,
    http::StatusCode,
    Json,
};

use serde::Serialize;
use super::AppState;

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
