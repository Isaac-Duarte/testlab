//! Thin HTTP handlers for desktop accessibility-tree inspection and window focusing:
//!
//! - `POST /api/machines/{id}/ui-tree`
//! - `POST /api/machines/{id}/focus-window`

use axum::extract::State;
use lab_core::{FocusWindowRequest, UiTreeRequest, UiTreeResponse};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult, OptionalApiJson};
use crate::services::guest as svc;
use crate::services::guest::FocusWindowResponse;
use crate::state::AppState;

/// Inspect visible desktop windows and interactive UI elements inside the active guest desktop.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/ui-tree",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body(content = Option<UiTreeRequest>, description = "Optional format, window filter, and traversal limits"),
    responses(
        (status = 200, body = UiTreeResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid window filter"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine not running, guest agent unavailable, or no active desktop session"),
        (status = 422, body = lab_core::ApiError, description = "Accessibility permission missing on guest OS"),
    )
)]
pub async fn ui_tree(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    OptionalApiJson(req): OptionalApiJson<UiTreeRequest>,
) -> AppResult<ApiJson<UiTreeResponse>> {
    Ok(ApiJson(svc::ui_tree(&st, &user, id, &req).await?))
}

/// Focus and raise a visible desktop window matching `title` and/or `process_name`.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/focus-window",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = FocusWindowRequest,
    responses(
        (status = 200, body = FocusWindowResponse),
        (status = 400, body = lab_core::ApiError, description = "Missing or invalid title/process_name filter"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine not running, no active desktop session, or window_not_found"),
    )
)]
pub async fn focus_window(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<FocusWindowRequest>,
) -> AppResult<ApiJson<FocusWindowResponse>> {
    Ok(ApiJson(svc::focus_window(&st, &user, id, &req).await?))
}
