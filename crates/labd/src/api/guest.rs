//! Thin HTTP handlers for direct guest-interaction endpoints:
//!
//! - `POST /api/machines/{id}/exec` — run a command inside the guest via the guest agent.
//! - `GET /api/machines/{id}/screenshot` — capture the guest's graphical display as PNG.
//! - `POST /api/machines/{id}/files/push` — write a base64-encoded file into the guest.
//! - `POST /api/machines/{id}/files/pull` — read a file from the guest as base64.
//! - `POST /api/machines/{id}/unlock` — unlock or sign into the console desktop server-side.
//! - `POST /api/machines/{id}/keys` — send keyboard chords / text to the virtual keyboard.
//! - `POST /api/machines/{id}/mouse` — send virtual pointer actions in framebuffer pixels.
//! - `POST /api/machines/{id}/wait-guest` — wait for QEMU guest-agent `guest-ping` readiness.
//! - `POST /api/machines/{id}/ui-tree` — inspect active desktop windows & UI elements.
//! - `POST /api/machines/{id}/clipboard` — read or write the active desktop clipboard.
//!
//! Access control, validation, interactive desktop orchestration, and audit logging live in
//! [`crate::services::guest`].

use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use lab_core::{
    ClipboardRequest, ClipboardResponse, GuestExecRequest, GuestExecResponse, GuestPullFileRequest,
    GuestPullFileResponse, GuestPushFileRequest, LabError, MouseRequest, MouseResponse,
    SendKeysRequest, SendKeysResponse, UiTreeRequest, UiTreeResponse, UnlockGuestResponse,
    WaitGuestRequest, WaitGuestResponse,
};
use serde::Deserialize;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::screenshot::CropRegion;
use crate::services::guest as svc;
use crate::state::AppState;

pub(crate) use svc::PUSH_BODY_LIMIT_BYTES;
#[cfg(test)]
pub(crate) use svc::{
    CLIPBOARD_B64_PREFIX, MAX_CLIPBOARD_BYTES, MAX_EXEC_OUTPUT_BYTES, MAX_FILE_BYTES,
    UITREE_JSON_PREFIX,
};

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

/// Optional query parameters for `GET /api/machines/{id}/screenshot`.
#[derive(Debug, Default, Deserialize, IntoParams)]
pub struct ScreenshotQuery {
    /// When `true`, overlay 50px/100px alignment grid lines and full-screen pixel labels.
    #[serde(default)]
    pub grid: Option<bool>,
    /// Crop origin X in full-screen pixels (must be paired with `y`, `w`, and `h`).
    #[serde(default)]
    pub x: Option<u32>,
    /// Crop origin Y in full-screen pixels (must be paired with `x`, `w`, and `h`).
    #[serde(default)]
    pub y: Option<u32>,
    /// Crop width in pixels (must be > 0 and paired with `x`, `y`, and `h`).
    #[serde(default)]
    pub w: Option<u32>,
    /// Crop height in pixels (must be > 0 and paired with `x`, `y`, and `w`).
    #[serde(default)]
    pub h: Option<u32>,
}

/// Capture a PNG screenshot of a running machine's graphical display, with optional cropping and
/// full-screen coordinate grid overlay.
#[utoipa::path(
    get,
    path = "/api/machines/{id}/screenshot",
    tag = "machines",
    params(
        ("id" = Uuid, Path, description = "Machine id"),
        ScreenshotQuery,
    ),
    responses(
        (status = 200, content_type = "image/png", body = Vec<u8>),
        (status = 400, body = lab_core::ApiError, description = "Invalid or out-of-bounds crop parameters"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived or not running"),
    )
)]
pub async fn screenshot(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<ScreenshotQuery>,
) -> AppResult<impl IntoResponse> {
    let crop = match (q.x, q.y, q.w, q.h) {
        (None, None, None, None) => None,
        (Some(x), Some(y), Some(w), Some(h)) => Some(CropRegion { x, y, w, h }),
        _ => {
            return Err(LabError::invalid(
                "Crop requires all four query parameters: x, y, w, and h",
                Some("Provide x, y, w, and h together (e.g. ?x=100&y=100&w=400&h=300), or omit all four."),
            )
            .into());
        }
    };
    let grid = q.grid.unwrap_or(false);
    let processed = svc::capture_screenshot(&st, &user, id, crop, grid).await?;

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if processed.width > 0 && processed.height > 0 {
        for (name, val) in [
            ("x-image-width", processed.width),
            ("x-image-height", processed.height),
            ("x-full-width", processed.full_width),
            ("x-full-height", processed.full_height),
            ("x-crop-x", processed.crop_x),
            ("x-crop-y", processed.crop_y),
        ] {
            if let Ok(hv) = HeaderValue::from_str(&val.to_string()) {
                headers.insert(HeaderName::from_static(name), hv);
            }
        }
    }

    Ok((StatusCode::OK, headers, processed.png))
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

/// Send named keyboard chords and/or printable ASCII text to a running machine's virtual keyboard.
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

/// Send virtual pointer actions (click, double-click, right/middle-click, move, drag, scroll)
/// in framebuffer pixel coordinates to a running machine's console.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/mouse",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = MouseRequest,
    responses(
        (status = 200, body = MouseResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid coordinates, screen dimensions, drag target, or scroll_delta"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived or not running"),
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

/// Inspect visible desktop windows and interactive UI elements inside the active guest desktop.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/ui-tree",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body(content = Option<UiTreeRequest>, description = "Optional window filter and traversal limits"),
    responses(
        (status = 200, body = UiTreeResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid window filter"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine not running, guest agent unavailable, or no active desktop session"),
    )
)]
pub async fn ui_tree(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: axum::body::Bytes,
) -> AppResult<ApiJson<UiTreeResponse>> {
    let req: UiTreeRequest = if body.iter().all(u8::is_ascii_whitespace) {
        UiTreeRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            LabError::invalid(
                format!("Invalid request body: {e}"),
                Some("Send {\"window\": \"...\", \"max_depth\": 3, \"max_elements\": 150}."),
            )
        })?
    };
    Ok(ApiJson(svc::ui_tree(&st, &user, id, &req).await?))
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
