//! Thin HTTP handlers for virtual keyboard, pointer, and input-release endpoints:
//!
//! - `POST /api/machines/{id}/keys`
//! - `POST /api/machines/{id}/mouse`
//! - `POST /api/machines/{id}/release-inputs`

use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{MouseRequest, MouseResponse, SendKeysRequest, SendKeysResponse};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::services::guest as svc;
use crate::state::AppState;

/// Send named keyboard chords and/or text to a running machine's virtual keyboard.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/keys",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = SendKeysRequest,
    responses(
        (status = 200, body = SendKeysResponse),
        (status = 400, body = lab_core::ApiError, description = "Empty input, unknown key name, unsupported text char, or limit exceeded"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived or not running"),
    )
)]
pub async fn send_keys(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<SendKeysRequest>,
) -> AppResult<ApiJson<SendKeysResponse>> {
    Ok(ApiJson(svc::send_keys(&st, &user, id, &req).await?))
}

/// Send virtual pointer actions (click, double/triple-click, right/middle-click, mouse down/up,
/// move, drag, vertical/horizontal scroll) in framebuffer pixel coordinates or by `target_ref`.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/mouse",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = MouseRequest,
    responses(
        (status = 200, body = MouseResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid coordinates, screen dimensions, drag target, or scroll deltas"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine not running or stale UI element ref"),
    )
)]
pub async fn mouse(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<MouseRequest>,
) -> AppResult<ApiJson<MouseResponse>> {
    Ok(ApiJson(svc::mouse(&st, &user, id, &req).await?))
}

/// Release all currently held virtual keyboard keys, modifiers, and mouse buttons on a running machine.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/release-inputs",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses(
        (status = 204, description = "All held virtual inputs released"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived or not running"),
    )
)]
pub async fn release_inputs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    svc::release_inputs(&st, &user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}
