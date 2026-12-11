use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::domain::{job::JobPayload, spec::{DesiredState, validate_secret_name}};

use super::{AppState, ApiError, ApiResult, require_app_id, required_json};

/// Lists secret names. Values never leave Dendrophylax.
pub async fn list(State(state): State<AppState>, Path(app_id): Path<String>) -> ApiResult<Json<Value>> {
    require_app_id(&app_id)?;
    let secrets = state.store.list_secrets(app_id).await?;
    Ok(Json(json!({ "secrets": secrets })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretValue {
    value: String,
}

/// Sets a secret. If the running spec uses it, a reconcile is queued so the
/// new value reaches the container.
pub async fn set(
    State(state): State<AppState>,
    Path((app_id, name)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_app_id(&app_id)?;
    validate_secret_name(&name).map_err(ApiError::unprocessable)?;
    let request: SecretValue = required_json(&body)?;
    if request.value.len() > 64 * 1024 || request.value.contains('\0') {
        return Err(ApiError::unprocessable("secret values are limited to 64 KiB of text"));
    }
    state.store.set_secret(app_id.clone(), name.clone(), request.value).await?;

    let in_use = state
        .store
        .get_application(app_id.clone())
        .await?
        .is_some_and(|app| {
            app.spec.desired == DesiredState::Running
                && app.spec.routed_service().is_some_and(|s| s.secrets.contains(&name))
        });
    let job = if in_use {
        let (_, Json(queued)) = state
            .enqueue(JobPayload::Reconcile { app_id, restore_snapshot: None, retry: true })
            .await?;
        queued["job"].clone()
    } else {
        Value::Null
    };
    Ok((StatusCode::OK, Json(json!({ "name": name, "job": job }))))
}

pub async fn delete(
    State(state): State<AppState>,
    Path((app_id, name)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    require_app_id(&app_id)?;
    let in_use = state
        .store
        .get_application(app_id.clone())
        .await?
        .is_some_and(|app| {
            app.spec.desired != DesiredState::Absent
                && app.spec.routed_service().is_some_and(|s| s.secrets.contains(&name))
        });
    if in_use {
        return Err(ApiError::conflict(format!("secret {name} is used by the current spec")));
    }
    if state.store.delete_secret(app_id, name.clone()).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found(format!("secret {name} not found")))
    }
}
