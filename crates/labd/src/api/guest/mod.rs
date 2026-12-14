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

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{
    ClipboardRequest, ClipboardResponse, GuestExecRequest, GuestExecResponse, GuestPullFileRequest,
    GuestPullFileResponse, GuestPushFileRequest, UnlockGuestResponse, WaitGuestRequest,
    WaitGuestResponse,
};
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouterExt as _};
use utoipa_axum::routes;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult, OptionalApiJson, parse_body_no_echo};
use crate::services::guest as svc;
use crate::state::AppState;

pub use act::{act, wait_for};
pub use input::{mouse, release_inputs, send_keys};
pub use screenshot::screenshot;
pub use ui_tree::{focus_window, ui_tree};

pub(crate) use svc::PUSH_BODY_LIMIT_BYTES;
pub use svc::{
    CLIPBOARD_B64_PREFIX, MAX_CLIPBOARD_BYTES, MAX_EXEC_OUTPUT_BYTES, MAX_FILE_BYTES,
    UITREE_JSON_PREFIX,
};

/// Mount all guest-interaction routes under `/api`.
pub(crate) fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(exec_command))
        .routes(routes!(screenshot::screenshot))
        .routes(
            routes!(push_file).layer(axum::extract::DefaultBodyLimit::max(PUSH_BODY_LIMIT_BYTES)),
        )
        .routes(routes!(pull_file))
        .routes(routes!(unlock))
        .routes(routes!(input::send_keys))
        .routes(routes!(input::mouse))
        .routes(routes!(input::release_inputs))
        .routes(routes!(wait_guest))
        .routes(routes!(ui_tree::ui_tree))
        .routes(routes!(ui_tree::focus_window))
        .routes(routes!(act::act))
        .routes(routes!(act::wait_for))
        .routes(routes!(clipboard))
}

/// Run a command inside a running machine via the guest agent.
#[utoipa::path(post, path = "/machines/{id}/exec", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), request_body = GuestExecRequest, responses((status = 200, body = GuestExecResponse)))]
pub async fn exec_command(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuestExecRequest>,
) -> AppResult<ApiJson<GuestExecResponse>> {
    Ok(ApiJson(svc::exec_command(&st, &user, id, &req).await?))
}

/// Write a base64-encoded file into a running machine via the guest agent (max 16 MiB decoded).
#[utoipa::path(post, path = "/machines/{id}/files/push", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), request_body = GuestPushFileRequest, responses((status = 204, description = "File written into the guest")))]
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
#[utoipa::path(post, path = "/machines/{id}/files/pull", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), request_body = GuestPullFileRequest, responses((status = 200, body = GuestPullFileResponse)))]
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
#[utoipa::path(post, path = "/machines/{id}/unlock", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), responses((status = 200, body = UnlockGuestResponse)))]
pub async fn unlock(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<UnlockGuestResponse>> {
    Ok(ApiJson(svc::unlock(&st, &user, id).await?))
}

/// Wait until a running machine's QEMU guest agent answers `guest-ping`.
#[utoipa::path(post, path = "/machines/{id}/wait-guest", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), request_body(content = Option<WaitGuestRequest>, description = "Optional timeout and wait_for_reboot settings"), responses((status = 200, body = WaitGuestResponse)))]
pub async fn wait_guest(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    OptionalApiJson(req): OptionalApiJson<WaitGuestRequest>,
) -> AppResult<ApiJson<WaitGuestResponse>> {
    Ok(ApiJson(svc::wait_guest(&st, &user, id, &req).await?))
}

/// Read or write the active guest desktop clipboard (`POST /api/machines/{id}/clipboard`).
///
/// Clipboard text is never logged to audit records, tracing, or error messages.
#[utoipa::path(post, path = "/machines/{id}/clipboard", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), request_body = ClipboardRequest, responses((status = 200, body = ClipboardResponse)))]
pub async fn clipboard(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<ClipboardResponse>> {
    let req: ClipboardRequest = parse_body_no_echo(&body)?;
    Ok(ApiJson(svc::clipboard(&st, &user, id, &req).await?))
}
