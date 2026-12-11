use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::domain::job::{JobPayload, JobStatus};

use super::{AppState, error::{ApiError, ApiResult}, require_app_id};

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    after: Option<i64>,
    limit: Option<usize>,
}

fn parse_job_id(id: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| ApiError::not_found(format!("job {id} not found")))
}

pub async fn list(State(state): State<AppState>, Query(query): Query<ListQuery>) -> ApiResult<Json<Value>> {
    let jobs = state.store.list_jobs(None, query.limit.unwrap_or(50)).await?;
    Ok(Json(json!({ "jobs": jobs })))
}

pub async fn list_for_app(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    require_app_id(&app_id)?;
    let jobs = state.store.list_jobs(Some(app_id), query.limit.unwrap_or(50)).await?;
    Ok(Json(json!({ "jobs": jobs })))
}

pub async fn get(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let id = parse_job_id(&id)?;
    let job = state
        .store
        .find_job(id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("job {id} not found")))?;
    Ok(Json(json!({ "job": job })))
}

pub async fn events(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<EventsQuery>,
) -> ApiResult<Json<Value>> {
    let id = parse_job_id(&id)?;
    if state.store.find_job(id).await?.is_none() {
        return Err(ApiError::not_found(format!("job {id} not found")));
    }
    let events = state
        .store
        .list_job_events(id, query.after.unwrap_or(0), query.limit.unwrap_or(200))
        .await?;
    Ok(Json(json!({ "events": events })))
}

pub async fn cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let id = parse_job_id(&id)?;
    let job = state.store.request_cancel(id).await?;
    if job.status == JobStatus::Running {
        state.control.cancel(id);
    }
    Ok((StatusCode::ACCEPTED, Json(json!({ "job": job }))))
}

pub async fn cleanup(State(state): State<AppState>) -> ApiResult<(StatusCode, Json<Value>)> {
    state.enqueue(JobPayload::Cleanup {}).await
}
