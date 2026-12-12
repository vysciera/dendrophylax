use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::StatusCode,
};
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::{
    releases::{ArchiveKind, ReleaseError, StagedUpload},
    util::sha256::Sha256,
};

use super::{AppState, ApiError, ApiResult, require_app_id, required_json};

impl From<ReleaseError> for ApiError {
    fn from(error: ReleaseError) -> Self {
        match error {
            ReleaseError::Invalid(message) => ApiError::unprocessable(message),
            ReleaseError::Archive(error) => ApiError::unprocessable(error.to_string()),
            ReleaseError::Storage(error) => error.into(),
            ReleaseError::Io(error) => {
                tracing::error!(%error, "release io error");
                ApiError::internal("release storage failed")
            }
        }
    }
}

/// Deletes a release no retained revision refers to.
pub async fn delete(
    State(state): State<AppState>,
    Path((app_id, release_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    require_app_id(&app_id)?;
    let release = state
        .store
        .get_release(release_id.clone())
        .await?
        .filter(|r| r.app_id == app_id)
        .ok_or_else(|| ApiError::not_found(format!("release {release_id} not found")))?;
    if state.store.referenced_release_ids().await?.contains(&release.id) {
        return Err(ApiError::conflict("a retained spec revision uses this release"));
    }
    state.releases()?.delete(&release).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list(State(state): State<AppState>, Path(app_id): Path<String>) -> ApiResult<Json<Value>> {
    require_app_id(&app_id)?;
    let releases = state.store.list_releases(Some(app_id)).await?;
    Ok(Json(json!({ "releases": releases })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageRequest {
    image: String,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    notes: Option<String>,
}

pub async fn create_image(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_app_id(&app_id)?;
    let request: ImageRequest = required_json(&body)?;
    let release = state
        .releases()?
        .create_image(&app_id, &request.image, request.digest, request.version, request.notes)
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "release": release }))))
}

#[derive(Debug, Deserialize)]
pub struct ArchiveQuery {
    /// `static` or `source`.
    kind: String,
    /// SHA-256 of the archive (hex, optionally prefixed with `sha256:`).
    sha256: String,
    version: Option<String>,
    notes: Option<String>,
}

/// Streams a ZIP upload into staging, hashing it as it arrives, then turns it
/// into a release.
pub async fn upload_archive(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    Query(query): Query<ArchiveQuery>,
    body: Body,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_app_id(&app_id)?;
    let kind = match query.kind.as_str() {
        "static" => ArchiveKind::Static,
        "source" => ArchiveKind::Source,
        other => return Err(ApiError::bad_request(format!("kind must be static or source, not {other:?}"))),
    };
    let releases = state.releases()?;
    let path = releases.staging_path();
    let staged = receive(body, &path, state.max_upload_bytes).await;
    let upload = match staged {
        Ok(upload) => upload,
        Err(error) => {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(error);
        }
    };
    let release = releases
        .create_from_archive(&app_id, kind, upload, &query.sha256, query.version, query.notes)
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "release": release }))))
}

async fn receive(body: Body, path: &std::path::Path, limit: u64) -> ApiResult<StagedUpload> {
    let io = |e: std::io::Error| {
        tracing::error!(error = %e, "staging upload failed");
        ApiError::internal("could not stage the upload")
    };
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await
        .map_err(io)?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut body = body;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| ApiError::bad_request(format!("upload interrupted: {e}")))?;
        if let Ok(data) = frame.into_data() {
            size += data.len() as u64;
            if size > limit {
                return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, format!("uploads are limited to {limit} bytes")));
            }
            hasher.update(&data);
            file.write_all(&data).await.map_err(io)?;
        }
    }
    file.sync_all().await.map_err(io)?;
    if size == 0 {
        return Err(ApiError::bad_request("the upload is empty"));
    }
    Ok(StagedUpload {
        path: path.to_path_buf(),
        sha256: hasher.finish_hex(),
        size,
    })
}
