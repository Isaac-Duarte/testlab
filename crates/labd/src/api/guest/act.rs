//! Thin HTTP handlers for batched macro actions and bounded condition waiting:
//!
//! - `POST /api/machines/{id}/act`
//! - `POST /api/machines/{id}/wait-for`

use axum::extract::State;
use lab_core::{GuestActRequest, GuestActResponse, GuestWaitForRequest, GuestWaitForResponse};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::services::guest as svc;
use crate::state::AppState;

/// Execute a sequential batch of guest input steps on the worker node with optional visual-settle
/// gating and a single post-action screenshot.
#[utoipa::path(post, path = "/machines/{id}/act", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), request_body = GuestActRequest, responses((status = 200, body = GuestActResponse)))]
pub async fn act(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuestActRequest>,
) -> AppResult<ApiJson<GuestActResponse>> {
    Ok(ApiJson(svc::act(&st, &user, id, &req).await?))
}

/// Wait until a visual (`screen_change`, `screen_settle`), UI (`ui_element`, `window`),
/// TCP `port`, or `process` condition holds on a running machine.
#[utoipa::path(post, path = "/machines/{id}/wait-for", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), request_body = GuestWaitForRequest, responses((status = 200, body = GuestWaitForResponse)))]
pub async fn wait_for(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuestWaitForRequest>,
) -> AppResult<ApiJson<GuestWaitForResponse>> {
    Ok(ApiJson(svc::wait_for(&st, &user, id, &req).await?))
}
