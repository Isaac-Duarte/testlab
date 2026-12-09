//! Thin HTTP handlers for machine archiving/restoration and golden-image backups.
//!
//! Archiving, restore, manifest I/O, and sparse-copy verification live in
//! [`crate::services::archive`].

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{ImageBackup, Job, LabError, RestoreImageRequest, RestoreMachineRequest};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::services::archive as svc;
use crate::state::AppState;

/// Archive a machine: stop it, copy it into the archive (self-contained, compressed), then
/// remove its VM and disk. It stays listed as archived until restored or deleted.
#[utoipa::path(post, path = "/api/machines/{id}/archive", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job),
        (status = 409, body = lab_core::ApiError, description = "Busy, already archived, archive drive missing or too full")))]
pub async fn archive_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::archive_machine(&st, &user, id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Put an archived machine back: copy it to the data disk, define it, and start it if asked.
/// The archive copy is removed once it's back.
#[utoipa::path(post, path = "/api/machines/{id}/restore", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body(content = Option<RestoreMachineRequest>, description = "Optional"),
    responses((status = 202, body = Job),
        (status = 409, body = lab_core::ApiError, description = "Not archived, archive drive missing, no room, or over quota")))]
pub async fn restore_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let req: RestoreMachineRequest = if body.iter().all(u8::is_ascii_whitespace) {
        RestoreMachineRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            LabError::invalid(
                format!("Invalid request body: {e}"),
                Some("Send {\"start\": true|false}."),
            )
        })?
    };
    let job = svc::restore_machine(&st, &user, id, req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Admins: copy a ready golden image into the archive (`labctl image backup`).
#[utoipa::path(post, path = "/api/images/{id}/backup", tag = "images",
    params(("id" = Uuid, Path, description = "Image id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn backup_image(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::backup_image(&st, &user, id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Admins: golden-image backups in the archive, newest first.
#[utoipa::path(get, path = "/api/images/backups", tag = "images",
    responses((status = 200, body = Vec<ImageBackup>), (status = 409, body = lab_core::ApiError)))]
pub async fn list_backups(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<ImageBackup>>> {
    Ok(ApiJson(svc::list_backups(&st, &user).await?))
}

/// Admins: copy a golden-image backup back into the library (same image id).
#[utoipa::path(post, path = "/api/images/restore", tag = "images",
    request_body = RestoreImageRequest,
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn restore_image(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<RestoreImageRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::restore_image(&st, &user, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}
