//! Thin HTTP handlers for direct guest-interaction endpoints:
//!
//! - `POST /api/machines/{id}/exec` — run a command inside the guest via the guest agent.
//! - `GET  /api/machines/{id}/screenshot` — capture the guest's graphical display as lossless PNG/WebP.
//! - `POST /api/machines/{id}/files/push` — write a base64-encoded file into the guest.
//! - `POST /api/machines/{id}/files/pull` — read a file from the guest as base64.
//! - `POST /api/machines/{id}/unlock` — unlock or sign into the console desktop server-side.
//! - `POST /api/machines/{id}/keys` — send keyboard chords / text to the virtual keyboard.
//! - `POST /api/machines/{id}/mouse` — send virtual pointer actions in framebuffer pixels or by ref.
//! - `POST /api/machines/{id}/release-inputs` — release all held virtual keys/modifiers/buttons.
//! - `POST /api/machines/{id}/wait-guest` — wait for QEMU guest-agent `guest-ping` readiness.
//! - `POST /api/machines/{id}/ui-tree` — inspect active desktop windows & UI elements (JSON/YAML).
//! - `POST /api/machines/{id}/focus-window` — focus and raise a matching desktop window.
//! - `POST /api/machines/{id}/act` — execute batched input steps with optional settle & screenshot.
//! - `POST /api/machines/{id}/wait-for` — wait for visual, UI, port, or process conditions.
//! - `POST /api/machines/{id}/clipboard` — read or write the active desktop clipboard.
//!
//! Access control, validation, interactive desktop orchestration, and audit logging live in
//! [`crate::services::guest`].

pub mod act;
pub mod input;
pub mod screenshot;
pub mod ui_tree;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use lab_core::{
    ClipboardRequest, ClipboardResponse, GuestExecRequest, GuestExecResponse, GuestPullFileRequest,
    GuestPullFileResponse, GuestPushFileRequest, LabError, UnlockGuestResponse, WaitGuestRequest,
    WaitGuestResponse,
};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::services::guest as svc;
use crate::state::AppState;

pub use act::{__path_act, __path_wait_for, act, wait_for};
pub use input::{
    __path_mouse, __path_release_inputs, __path_send_keys, mouse, release_inputs, send_keys,
};
pub use screenshot::{__path_screenshot, screenshot};
pub use ui_tree::{__path_focus_window, __path_ui_tree, focus_window, ui_tree};

pub(crate) use svc::PUSH_BODY_LIMIT_BYTES;
#[cfg(test)]
pub(crate) use svc::{
    CLIPBOARD_B64_PREFIX, MAX_CLIPBOARD_BYTES, MAX_EXEC_OUTPUT_BYTES, MAX_FILE_BYTES,
    UITREE_JSON_PREFIX,
};

/// Mount all guest-interaction routes under `/api`.
pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/machines/{id}/exec", post(exec_command))
        .route("/machines/{id}/screenshot", get(screenshot))
        .route(
            "/machines/{id}/files/push",
            post(push_file).layer(axum::extract::DefaultBodyLimit::max(PUSH_BODY_LIMIT_BYTES)),
        )
        .route("/machines/{id}/files/pull", post(pull_file))
        .route("/machines/{id}/unlock", post(unlock))
        .route("/machines/{id}/keys", post(send_keys))
        .route("/machines/{id}/mouse", post(mouse))
        .route("/machines/{id}/release-inputs", post(release_inputs))
        .route("/machines/{id}/wait-guest", post(wait_guest))
        .route("/machines/{id}/ui-tree", post(ui_tree))
        .route("/machines/{id}/focus-window", post(focus_window))
        .route("/machines/{id}/act", post(act))
        .route("/machines/{id}/wait-for", post(wait_for))
        .route("/machines/{id}/clipboard", post(clipboard))
}

/// Run a command inside a running machine via the guest agent.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/exec",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = GuestExecRequest,
    responses(
        (status = 200, body = GuestExecResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid command, args, or timeout"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived, not running, or guest agent not ready"),
    )
)]
pub async fn exec_command(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuestExecRequest>,
) -> AppResult<ApiJson<GuestExecResponse>> {
    Ok(ApiJson(svc::exec_command(&st, &user, id, &req).await?))
}

/// Write a base64-encoded file into a running machine via the guest agent (max 16 MiB decoded).
#[utoipa::path(
    post,
    path = "/api/machines/{id}/files/push",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = GuestPushFileRequest,
    responses(
        (status = 204, description = "File written into the guest"),
        (status = 400, body = lab_core::ApiError, description = "Invalid path, invalid base64, or file exceeds 16 MiB"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived, not running, or guest agent not ready"),
    )
)]
pub async fn push_file(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuestPushFileRequest>,
) -> AppResult<StatusCode> {
    svc::push_file(&st, &user, id, &req).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Read a file from a running machine via the guest agent, returning base64 contents.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/files/pull",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = GuestPullFileRequest,
    responses(
        (status = 200, body = GuestPullFileResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid path or max_bytes out of range"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived, not running, or guest agent not ready"),
    )
)]
pub async fn pull_file(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuestPullFileRequest>,
) -> AppResult<ApiJson<GuestPullFileResponse>> {
    Ok(ApiJson(svc::pull_file(&st, &user, id, &req).await?))
}

/// Unlock or sign into a running machine's graphical console desktop server-side without exposing
/// guest credentials to the caller.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/unlock",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses(
        (status = 200, body = UnlockGuestResponse),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived, not running, or has no stored guest login"),
        (status = 422, body = lab_core::ApiError, description = "Unsupported guest OS or backend"),
    )
)]
pub async fn unlock(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<UnlockGuestResponse>> {
    Ok(ApiJson(svc::unlock(&st, &user, id).await?))
}

/// Wait until a running machine's QEMU guest agent answers `guest-ping`.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/wait-guest",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body(content = Option<WaitGuestRequest>, description = "Optional timeout and wait_for_reboot settings"),
    responses(
        (status = 200, body = WaitGuestResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid timeout_secs"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived or not running"),
    )
)]
pub async fn wait_guest(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: axum::body::Bytes,
) -> AppResult<ApiJson<WaitGuestResponse>> {
    let req: WaitGuestRequest = if body.iter().all(u8::is_ascii_whitespace) {
        WaitGuestRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            LabError::invalid(
                format!("Invalid request body: {e}"),
                Some("Send {\"timeout_secs\": 120, \"wait_for_reboot\": false}."),
            )
        })?
    };
    Ok(ApiJson(svc::wait_guest(&st, &user, id, &req).await?))
}

/// Read or write the active guest desktop clipboard (`POST /api/machines/{id}/clipboard`).
///
/// Clipboard text is never logged to audit records, tracing, or error messages.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/clipboard",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = ClipboardRequest,
    responses(
        (status = 200, body = ClipboardResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid action/text/paste or text exceeds 64 KiB"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine not running, guest agent unavailable, or no active desktop session"),
    )
)]
pub async fn clipboard(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<ClipboardRequest>,
) -> AppResult<ApiJson<ClipboardResponse>> {
    Ok(ApiJson(svc::clipboard(&st, &user, id, &req).await?))
}
