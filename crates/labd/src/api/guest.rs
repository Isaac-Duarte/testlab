//! Direct guest-interaction endpoints for automation and MCP:
//!
//! - `POST /api/machines/{id}/exec` — run a command inside the guest via the guest agent.
//! - `GET /api/machines/{id}/screenshot` — capture the guest's graphical display as PNG.
//! - `POST /api/machines/{id}/files/push` — write a base64-encoded file into the guest.
//! - `POST /api/machines/{id}/files/pull` — read a file from the guest as base64.
//!
//! Every endpoint requires an authenticated user who may use the machine (owner, admin, or
//! shared-machine user — the same rule as console access), refuses imported/non-Testlab
//! machines, refuses archived or non-running machines, and records audit entries for
//! command execution and file transfers.

use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::keymap::{self, code as keycode};
use lab_core::mouse::{png_dimensions, scale_to_tablet};
use lab_core::{
    ClipboardAction, ClipboardRequest, ClipboardResponse, ExecShell, GuestExecRequest,
    GuestExecResponse, GuestPullFileRequest, GuestPullFileResponse, GuestPushFileRequest, LabError,
    LabResult, Machine, MachineState, MouseAction, MouseButton, MouseInputEvent, MouseRequest,
    MouseResponse, OsFamily, Provider, SendKeysRequest, SendKeysResponse, UiTreeRequest,
    UiTreeResponse, UnlockGuestResponse, WaitGuestRequest, WaitGuestResponse,
};
use serde::Deserialize;
use tokio::io::AsyncReadExt as _;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::screenshot::CropRegion;
use crate::services::machines::{audit, load_usable, provider_for};
use crate::state::AppState;

/// Default guest exec timeout when `timeout_secs` is omitted.
const DEFAULT_TIMEOUT_SECS: u32 = 60;
const MIN_TIMEOUT_SECS: u32 = 1;
const MAX_TIMEOUT_SECS: u32 = 600;

/// Maximum UTF-8 bytes returned for each of `stdout` and `stderr` in [`GuestExecResponse`].
pub(crate) const MAX_EXEC_OUTPUT_BYTES: usize = 256 * 1024;

/// Maximum decoded file size for guest file push and pull (16 MiB).
pub(crate) const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Default byte cap for `POST /api/machines/{id}/files/pull` (4 MiB).
pub(crate) const DEFAULT_PULL_MAX_BYTES: u32 = 4 * 1024 * 1024;

/// Axum body limit for `POST /api/machines/{id}/files/push` (fits 16 MiB base64 + JSON envelope).
pub(crate) const PUSH_BODY_LIMIT_BYTES: usize = 24 * 1024 * 1024;

const MAX_PATH_LEN: usize = 4096;
const AUDIT_COMMAND_PREVIEW_CHARS: usize = 120;

/// Maximum key chords accepted per `POST /api/machines/{id}/keys` call.
const MAX_KEYS_COUNT: usize = 64;
/// Maximum ASCII characters accepted in `SendKeysRequest::text`.
const MAX_TEXT_LEN: usize = 256;
/// Default delay between keyboard events (milliseconds).
const DEFAULT_KEY_DELAY_MS: u32 = 40;
/// Maximum delay between keyboard events (milliseconds).
const MAX_KEY_DELAY_MS: u32 = 500;
/// Maximum scroll wheel ticks per `POST /api/machines/{id}/mouse` call.
const MAX_SCROLL_DELTA: i32 = 20;

#[cfg(not(test))]
const MOUSE_MOVE_SETTLE_MS: u64 = 30;
#[cfg(test)]
const MOUSE_MOVE_SETTLE_MS: u64 = 0;

#[cfg(not(test))]
const MOUSE_CLICK_HOLD_MS: u64 = 40;
#[cfg(test)]
const MOUSE_CLICK_HOLD_MS: u64 = 0;

#[cfg(not(test))]
const MOUSE_DOUBLE_CLICK_GAP_MS: u64 = 80;
#[cfg(test)]
const MOUSE_DOUBLE_CLICK_GAP_MS: u64 = 0;

#[cfg(not(test))]
const MOUSE_DRAG_STEP_MS: u64 = 20;
#[cfg(test)]
const MOUSE_DRAG_STEP_MS: u64 = 0;

#[cfg(not(test))]
const MOUSE_DRAG_RELEASE_SETTLE_MS: u64 = 50;
#[cfg(test)]
const MOUSE_DRAG_RELEASE_SETTLE_MS: u64 = 0;

#[cfg(not(test))]
const MOUSE_SCROLL_GAP_MS: u64 = 25;
#[cfg(test)]
const MOUSE_SCROLL_GAP_MS: u64 = 0;

#[cfg(not(test))]
const UNLOCK_CURTAIN_SETTLE_MS: u64 = 800;
#[cfg(test)]
const UNLOCK_CURTAIN_SETTLE_MS: u64 = 1;

#[cfg(not(test))]
const UNLOCK_SHORT_SETTLE_MS: u64 = 300;
#[cfg(test)]
const UNLOCK_SHORT_SETTLE_MS: u64 = 1;

#[cfg(not(test))]
const UNLOCK_KEY_PACE_MS: u64 = 35;
#[cfg(test)]
const UNLOCK_KEY_PACE_MS: u64 = 0;

#[cfg(not(test))]
const UNLOCK_POLL_INTERVAL_MS: u64 = 1000;
#[cfg(test)]
const UNLOCK_POLL_INTERVAL_MS: u64 = 5;

#[cfg(not(test))]
const UNLOCK_POLL_ATTEMPTS: usize = 15;
#[cfg(test)]
const UNLOCK_POLL_ATTEMPTS: usize = 3;

/// Default timeout for `POST /api/machines/{id}/wait-guest` when omitted.
const DEFAULT_WAIT_GUEST_TIMEOUT_SECS: u32 = 120;

#[cfg(not(test))]
const WAIT_GUEST_POLL_MS: u64 = 1000;
#[cfg(test)]
const WAIT_GUEST_POLL_MS: u64 = 5;

#[cfg(not(test))]
const WAIT_GUEST_REBOOT_DROP_MS: u64 = 25_000;
#[cfg(test)]
const WAIT_GUEST_REBOOT_DROP_MS: u64 = 100;

/// Maximum UTF-8 bytes allowed for guest clipboard get/set (64 KiB).
pub(crate) const MAX_CLIPBOARD_BYTES: usize = 65_536;

/// Marker prefix printed by UI tree scripts before the compact JSON payload.
pub(crate) const UITREE_JSON_PREFIX: &str = "TESTLAB_UITREE_JSON:";

/// Marker prefix printed by clipboard `get` scripts before the Base64 UTF-8 payload.
pub(crate) const CLIPBOARD_B64_PREFIX: &str = "TESTLAB_CLIP_B64:";

/// Default / clamped bounds for `POST /api/machines/{id}/ui-tree`.
const DEFAULT_UI_TREE_MAX_DEPTH: u32 = 3;
const MIN_UI_TREE_MAX_DEPTH: u32 = 1;
const MAX_UI_TREE_MAX_DEPTH: u32 = 6;
const DEFAULT_UI_TREE_MAX_ELEMENTS: u32 = 150;
const MIN_UI_TREE_MAX_ELEMENTS: u32 = 1;
const MAX_UI_TREE_MAX_ELEMENTS: u32 = 500;
const MAX_UI_WINDOW_FILTER_LEN: usize = 256;

#[cfg(not(test))]
const CLIPBOARD_PASTE_SETTLE_MS: u64 = 50;
#[cfg(test)]
const CLIPBOARD_PASTE_SETTLE_MS: u64 = 0;

/// Suffix appended by `lab-libvirt`'s QGA runner when QEMU itself truncated output.
const QGA_TRUNCATED_MARKER: &str = "[output truncated by the guest agent]";

/// Load a Testlab-created running machine that `user` may use (owner, admin, or shared).
async fn load_running_guest(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Machine> {
    let m = load_usable(st, user, id).await?;
    if m.imported {
        return Err(LabError::forbidden(
            format!(
                "{} is an imported machine, so guest operations are not allowed",
                m.name
            ),
            Some(
                "Only machines created by Testlab allow guest commands, screenshots, and file transfers.",
            ),
        ));
    }
    if m.state != MachineState::Running {
        return Err(LabError::conflict(
            format!("Machine must be running ({} is not running)", m.name),
            Some("Start the machine first."),
        ));
    }
    Ok(m)
}

fn validate_guest_path(path: &str) -> LabResult<()> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(LabError::invalid("File path must not be empty", None).on_field("path"));
    }
    if path.len() > MAX_PATH_LEN {
        return Err(LabError::invalid(
            format!("File path exceeds {MAX_PATH_LEN} characters"),
            None,
        )
        .on_field("path"));
    }
    if path.contains('\0') {
        return Err(
            LabError::invalid("File path must not contain NUL bytes", None).on_field("path"),
        );
    }
    if path.ends_with('/') || path.ends_with('\\') {
        return Err(LabError::invalid(
            "File path must point to a file, not a directory",
            Some("Provide a full file path such as /tmp/test.txt or C:\\Temp\\test.txt."),
        )
        .on_field("path"));
    }
    Ok(())
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes on a valid char boundary.
/// Returns `(truncated_string, was_truncated)`.
fn truncate_utf8(mut s: String, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    (s, true)
}

/// Sensitive parameter keywords whose values are redacted in audit command previews.
const SECRET_KEYS: &[&str] = &[
    "pass", "pwd", "secret", "token", "key", "auth", "cred", "code", "cookie", "bearer",
];

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SECRET_KEYS.iter().any(|needle| lower.contains(needle))
}

/// Produce a short, single-line, redacted command preview for the audit log.
pub(crate) fn preview_command(command: &str, args: &[String], shell: bool) -> String {
    let raw = if shell || args.is_empty() {
        command.to_owned()
    } else {
        format!("{command} {}", args.join(" "))
    };
    let mut parts: Vec<String> = Vec::new();
    let mut redact_next = false;
    for tok in raw.split_whitespace() {
        if redact_next {
            parts.push("[REDACTED]".to_owned());
            redact_next = false;
            continue;
        }
        if let Some((k, _v)) = tok.split_once('=')
            && is_secret_key(k)
        {
            parts.push(format!("{k}=[REDACTED]"));
            continue;
        }
        if tok.starts_with('-') && is_secret_key(tok.trim_start_matches('-')) {
            parts.push(tok.to_owned());
            redact_next = true;
            continue;
        }
        parts.push(tok.to_owned());
    }
    let joined = parts.join(" ");
    if joined.chars().count() <= AUDIT_COMMAND_PREVIEW_CHARS {
        return joined;
    }
    let prefix: String = joined.chars().take(AUDIT_COMMAND_PREVIEW_CHARS).collect();
    format!("{prefix}…")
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
    if req.command.trim().is_empty() {
        return Err(LabError::invalid("Command must not be empty", None)
            .on_field("command")
            .into());
    }
    let is_shell = req.shell.is_shell();
    if is_shell && !req.args.is_empty() {
        return Err(LabError::invalid(
            "Do not pass `args` when `shell` is enabled",
            Some("Include arguments inside `command`, or set `shell` to false."),
        )
        .on_field("args")
        .into());
    }
    let timeout_secs = req.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
        return Err(LabError::invalid(
            format!("timeout_secs must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}"),
            None,
        )
        .on_field("timeout_secs")
        .into());
    }

    let m = load_running_guest(&st, &user, id).await?;
    let resolved_shell = req.shell.resolve(m.os)?;
    let provider = provider_for(&st, &m.provider)?;

    let out = match crate::guest_session::run_guest_command(
        &st,
        &m,
        provider.as_ref(),
        &req.command,
        &req.args,
        resolved_shell,
        req.interactive,
        Duration::from_secs(u64::from(timeout_secs)),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(crate::guest::explain_no_agent(&st, &m, e).await.into()),
    };

    let qga_truncated =
        out.stdout.ends_with(QGA_TRUNCATED_MARKER) || out.stderr.ends_with(QGA_TRUNCATED_MARKER);
    let (stdout, out_trunc) = truncate_utf8(out.stdout, MAX_EXEC_OUTPUT_BYTES);
    let (stderr, err_trunc) = truncate_utf8(out.stderr, MAX_EXEC_OUTPUT_BYTES);
    let truncated = qga_truncated || out_trunc || err_trunc;

    audit(
        &st,
        &user,
        "machine.exec",
        &m,
        serde_json::json!({
            "command": preview_command(&req.command, &req.args, is_shell),
            "shell": resolved_shell.map_or("direct", lab_core::ExecShell::as_str),
            "interactive": req.interactive,
            "exit_code": out.exit_code,
            "truncated": truncated,
        }),
    )
    .await?;

    Ok(ApiJson(GuestExecResponse {
        exit_code: out.exit_code,
        stdout,
        stderr,
        truncated,
    }))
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

    let m = load_running_guest(&st, &user, id).await?;
    let provider = provider_for(&st, &m.provider)?;
    let raw_png = provider.screenshot(&m.backend_ref).await?;
    let processed = crate::screenshot::process_screenshot(&raw_png, crop, grid)?;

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
    validate_guest_path(&req.path)?;
    // Reject absurdly large base64 strings before allocating the decode buffer.
    let max_b64_len = (MAX_FILE_BYTES / 3 + 2) * 4 + 1024;
    if req.content_base64.len() > max_b64_len {
        return Err(LabError::invalid(
            format!("File exceeds the {} MiB limit", MAX_FILE_BYTES >> 20),
            None,
        )
        .on_field("content_base64")
        .into());
    }
    let bytes = B64.decode(&req.content_base64).map_err(|e| {
        LabError::invalid(
            format!("content_base64 is not valid base64: {e}"),
            Some("Encode the file using standard base64 without whitespace."),
        )
        .on_field("content_base64")
    })?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(LabError::invalid(
            format!("File exceeds the {} MiB limit", MAX_FILE_BYTES >> 20),
            None,
        )
        .on_field("content_base64")
        .into());
    }

    let m = load_running_guest(&st, &user, id).await?;
    let provider = provider_for(&st, &m.provider)?;

    let dir = tempfile::tempdir().map_err(crate::error::internal)?;
    let local = dir.path().join("payload");
    tokio::fs::write(&local, &bytes)
        .await
        .map_err(crate::error::internal)?;

    let written = match provider.push_file(&m.backend_ref, &local, &req.path).await {
        Ok(n) => n,
        Err(e) => return Err(crate::guest::explain_no_agent(&st, &m, e).await.into()),
    };

    audit(
        &st,
        &user,
        "machine.file_push",
        &m,
        serde_json::json!({
            "path": &req.path,
            "size_bytes": written,
        }),
    )
    .await?;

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
    validate_guest_path(&req.path)?;
    let max_bytes = req.max_bytes.unwrap_or(DEFAULT_PULL_MAX_BYTES);
    let max_allowed = MAX_FILE_BYTES as u32;
    if !(1..=max_allowed).contains(&max_bytes) {
        return Err(LabError::invalid(
            format!("max_bytes must be between 1 and {max_allowed}"),
            None,
        )
        .on_field("max_bytes")
        .into());
    }

    let m = load_running_guest(&st, &user, id).await?;
    let provider = provider_for(&st, &m.provider)?;

    let dir = tempfile::tempdir().map_err(crate::error::internal)?;
    let local = dir.path().join("pulled");
    if let Err(e) = provider.pull_file(&m.backend_ref, &req.path, &local).await {
        return Err(crate::guest::explain_no_agent(&st, &m, e).await.into());
    }

    let size_bytes = tokio::fs::metadata(&local)
        .await
        .map_err(crate::error::internal)?
        .len();
    let cap = u64::from(max_bytes);
    let mut buf = Vec::with_capacity(size_bytes.min(cap) as usize);
    let f = tokio::fs::File::open(&local)
        .await
        .map_err(crate::error::internal)?;
    f.take(cap)
        .read_to_end(&mut buf)
        .await
        .map_err(crate::error::internal)?;

    let truncated = size_bytes > cap;
    let content_base64 = B64.encode(&buf);

    audit(
        &st,
        &user,
        "machine.file_pull",
        &m,
        serde_json::json!({
            "path": &req.path,
            "size_bytes": size_bytes,
            "truncated": truncated,
        }),
    )
    .await?;

    Ok(ApiJson(GuestPullFileResponse {
        content_base64,
        size_bytes,
        truncated,
    }))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct WindowsSessionState {
    explorer: bool,
    logon_ui: bool,
    disconnected_session_id: Option<String>,
}

impl WindowsSessionState {
    fn is_unlocked(&self) -> bool {
        self.explorer && !self.logon_ui
    }
}

fn parse_windows_probe(stdout: &str) -> Option<WindowsSessionState> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with("EXPLORER=") {
            continue;
        }
        let mut st = WindowsSessionState::default();
        for part in trimmed.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                match k {
                    "EXPLORER" => st.explorer = v == "1",
                    "LOGONUI" => st.logon_ui = v == "1",
                    "DISC" if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
                        st.disconnected_session_id = Some(v.to_owned());
                    }
                    _ => {}
                }
            }
        }
        return Some(st);
    }
    None
}

async fn probe_windows_session(
    provider: &dyn Provider,
    backend_ref: &str,
    preferred_user: Option<&str>,
) -> Option<WindowsSessionState> {
    let escaped_user = preferred_user.unwrap_or("labadmin").replace('\'', "''");
    let script = format!(
        "$hasExplorer = @(Get-Process -Name explorer -ErrorAction SilentlyContinue).Count -gt 0; \
         $hasLogonUI = @(Get-Process -Name LogonUI -ErrorAction SilentlyContinue).Count -gt 0; \
         $discId = ''; \
         try {{ \
             foreach ($line in (& quser.exe 2>$null)) {{ \
                 if ($line -match '^\\s*>?(\\S+)\\s+(?:\\S+\\s+)?(\\d+)\\s+Disc\\b') {{ \
                     $u = $Matches[1]; $sid = $Matches[2]; \
                     if ($u -ieq '{escaped_user}' -or -not $discId) {{ $discId = $sid }} \
                 }} \
             }} \
         }} catch {{}}; \
         Write-Output ('EXPLORER={{0}};LOGONUI={{1}};DISC={{2}}' -f [int]$hasExplorer, [int]$hasLogonUI, $discId)"
    );
    let args = vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script,
    ];
    let out = provider
        .exec(
            backend_ref,
            crate::images::golden::POWERSHELL,
            &args,
            Some(Duration::from_secs(15)),
        )
        .await
        .ok()?;
    (out.exit_code == 0)
        .then(|| parse_windows_probe(&out.stdout))
        .flatten()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct LinuxSessionState {
    unlocked: bool,
    locked: bool,
    greeter: bool,
}

fn parse_linux_probe(stdout: &str) -> Option<LinuxSessionState> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with("UNLOCKED=") {
            continue;
        }
        let mut st = LinuxSessionState::default();
        for part in trimmed.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                match k {
                    "UNLOCKED" => st.unlocked = v == "1",
                    "LOCKED" => st.locked = v == "1",
                    "GREETER" => st.greeter = v == "1",
                    _ => {}
                }
            }
        }
        return Some(st);
    }
    None
}

async fn probe_linux_session(
    provider: &dyn Provider,
    backend_ref: &str,
) -> Option<LinuxSessionState> {
    let script = "\
unlocked=0; locked=0; greeter=0; \
for sid in $(loginctl list-sessions --no-legend 2>/dev/null | awk '{print $1}'); do \
  Type=''; State=''; LockedHint=''; Class=''; \
  for kv in $(loginctl show-session \"$sid\" -p Type -p State -p LockedHint -p Class 2>/dev/null); do \
    case \"$kv\" in \
      Type=*) Type=\"${kv#Type=}\" ;; \
      State=*) State=\"${kv#State=}\" ;; \
      LockedHint=*) LockedHint=\"${kv#LockedHint=}\" ;; \
      Class=*) Class=\"${kv#Class=}\" ;; \
    esac; \
  done; \
  if [ \"$Class\" = \"greeter\" ]; then greeter=1; fi; \
  if [ \"$Class\" = \"user\" ] && { [ \"$Type\" = \"x11\" ] || [ \"$Type\" = \"wayland\" ]; } && [ \"$State\" = \"active\" ]; then \
    if [ \"$LockedHint\" = \"no\" ]; then unlocked=1; else locked=1; fi; \
  fi; \
done; \
printf 'UNLOCKED=%s;LOCKED=%s;GREETER=%s\\n' \"$unlocked\" \"$locked\" \"$greeter\"";
    let args = vec!["-lc".into(), script.into()];
    let out = provider
        .exec(backend_ref, "/bin/sh", &args, Some(Duration::from_secs(15)))
        .await
        .ok()?;
    (out.exit_code == 0)
        .then(|| parse_linux_probe(&out.stdout))
        .flatten()
}

async fn send_chord_sequence(
    provider: &dyn Provider,
    backend_ref: &str,
    chords: &[Vec<u32>],
    delay_ms: u64,
) -> LabResult<()> {
    for (idx, chord) in chords.iter().enumerate() {
        provider.send_key(backend_ref, chord).await?;
        if delay_ms > 0 && idx + 1 < chords.len() {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }
    Ok(())
}

async fn unlock_windows(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
) -> LabResult<UnlockGuestResponse> {
    let guest = crate::images::store::get_guest(&st.db, &st.secrets, m.id).await?;
    let preferred_user = guest.as_ref().map(|g| g.username.clone());

    // 1. Check current session state via QGA.
    let initial = probe_windows_session(provider, &m.backend_ref, preferred_user.as_deref()).await;
    if initial
        .as_ref()
        .is_some_and(WindowsSessionState::is_unlocked)
    {
        return Ok(UnlockGuestResponse {
            unlocked: true,
            method: "already_unlocked".into(),
            detail: "Windows console desktop is already signed in and unlocked.".into(),
        });
    }

    // 2. If a disconnected RDP session exists, reattach it straight to the console via tscon.
    if let Some(sid) = initial
        .as_ref()
        .and_then(|s| s.disconnected_session_id.as_deref())
    {
        let args = vec![sid.to_owned(), "/dest:console".into()];
        if let Ok(out) = provider
            .exec(
                &m.backend_ref,
                r"C:\Windows\System32\tscon.exe",
                &args,
                Some(Duration::from_secs(15)),
            )
            .await
            && out.exit_code == 0
        {
            tokio::time::sleep(Duration::from_millis(UNLOCK_CURTAIN_SETTLE_MS)).await;
            if probe_windows_session(provider, &m.backend_ref, preferred_user.as_deref())
                .await
                .as_ref()
                .is_some_and(WindowsSessionState::is_unlocked)
            {
                return Ok(UnlockGuestResponse {
                    unlocked: true,
                    method: "tscon".into(),
                    detail: "Reattached disconnected Windows session to the console desktop."
                        .into(),
                });
            }
        }
    }

    // 3. Sign in / unlock via virtual keyboard using the server-side decrypted guest password.
    let Some(guest) = guest.filter(|g| !g.password.is_empty()) else {
        return Err(LabError::conflict(
            format!("{} has no stored guest password to unlock with", m.name),
            Some(
                "Only Testlab-provisioned machines with a local guest login can be unlocked automatically.",
            ),
        ));
    };
    let password_chords = keymap::text_to_keycodes(&guest.password)?;

    // Dismiss Windows Server Secure Attention Sequence (Ctrl+Alt+Del) or Win10/11 lock curtain.
    provider
        .send_key(
            &m.backend_ref,
            &[keycode::LEFTCTRL, keycode::LEFTALT, keycode::DELETE],
        )
        .await?;
    tokio::time::sleep(Duration::from_millis(UNLOCK_CURTAIN_SETTLE_MS)).await;

    provider.send_key(&m.backend_ref, &[keycode::SPACE]).await?;
    tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;

    // Clear any stray characters in the password box before typing the password.
    provider
        .send_key(&m.backend_ref, &[keycode::LEFTCTRL, keycode::A])
        .await?;
    provider
        .send_key(&m.backend_ref, &[keycode::BACKSPACE])
        .await?;
    tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;

    send_chord_sequence(
        provider,
        &m.backend_ref,
        &password_chords,
        UNLOCK_KEY_PACE_MS,
    )
    .await?;
    provider.send_key(&m.backend_ref, &[keycode::ENTER]).await?;

    for _ in 0..UNLOCK_POLL_ATTEMPTS {
        tokio::time::sleep(Duration::from_millis(UNLOCK_POLL_INTERVAL_MS)).await;
        if probe_windows_session(provider, &m.backend_ref, preferred_user.as_deref())
            .await
            .as_ref()
            .is_some_and(WindowsSessionState::is_unlocked)
        {
            return Ok(UnlockGuestResponse {
                unlocked: true,
                method: "send_key".into(),
                detail: "Signed into the Windows console desktop via virtual keyboard.".into(),
            });
        }
    }

    Ok(UnlockGuestResponse {
        unlocked: false,
        method: "send_key".into(),
        detail: if initial.is_none() {
            "Sent sign-in keystrokes via virtual keyboard, but the QEMU guest agent was unavailable to verify unlock.".into()
        } else {
            "Sent sign-in keystrokes via virtual keyboard, but Windows still appears to be on the lock or login screen.".into()
        },
    })
}

async fn unlock_linux(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
) -> LabResult<UnlockGuestResponse> {
    // 1. Check current graphical session state via loginctl.
    let initial = probe_linux_session(provider, &m.backend_ref).await;
    if initial.as_ref().is_some_and(|s| s.unlocked) {
        return Ok(UnlockGuestResponse {
            unlocked: true,
            method: "already_unlocked".into(),
            detail: "Linux graphical console session is already active and unlocked.".into(),
        });
    }

    // 2. Try loginctl unlock-sessions for an existing locked session.
    let unlock_args = vec!["-lc".into(), "loginctl unlock-sessions".into()];
    if let Ok(out) = provider
        .exec(
            &m.backend_ref,
            "/bin/sh",
            &unlock_args,
            Some(Duration::from_secs(15)),
        )
        .await
        && out.exit_code == 0
    {
        tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;
        if probe_linux_session(provider, &m.backend_ref)
            .await
            .is_some_and(|s| s.unlocked)
        {
            return Ok(UnlockGuestResponse {
                unlocked: true,
                method: "loginctl".into(),
                detail: "Unlocked Linux graphical session via loginctl.".into(),
            });
        }
    }

    // 3. Fall back to typing the server-side decrypted guest password at the greeter/lock screen.
    let guest = crate::images::store::get_guest(&st.db, &st.secrets, m.id).await?;
    let Some(guest) = guest.filter(|g| !g.password.is_empty()) else {
        return Err(LabError::conflict(
            format!("{} has no stored guest password to unlock with", m.name),
            Some(
                "Only Testlab-provisioned machines with a local guest login can be unlocked automatically.",
            ),
        ));
    };
    let password_chords = keymap::text_to_keycodes(&guest.password)?;

    provider.send_key(&m.backend_ref, &[keycode::ENTER]).await?;
    tokio::time::sleep(Duration::from_millis(UNLOCK_CURTAIN_SETTLE_MS)).await;

    provider
        .send_key(&m.backend_ref, &[keycode::LEFTCTRL, keycode::A])
        .await?;
    provider
        .send_key(&m.backend_ref, &[keycode::BACKSPACE])
        .await?;
    tokio::time::sleep(Duration::from_millis(UNLOCK_SHORT_SETTLE_MS)).await;

    send_chord_sequence(
        provider,
        &m.backend_ref,
        &password_chords,
        UNLOCK_KEY_PACE_MS,
    )
    .await?;
    provider.send_key(&m.backend_ref, &[keycode::ENTER]).await?;

    for _ in 0..UNLOCK_POLL_ATTEMPTS {
        tokio::time::sleep(Duration::from_millis(UNLOCK_POLL_INTERVAL_MS)).await;
        if probe_linux_session(provider, &m.backend_ref)
            .await
            .is_some_and(|s| s.unlocked)
        {
            return Ok(UnlockGuestResponse {
                unlocked: true,
                method: "send_key".into(),
                detail: "Signed into the Linux graphical desktop via virtual keyboard.".into(),
            });
        }
    }

    Ok(UnlockGuestResponse {
        unlocked: false,
        method: "send_key".into(),
        detail: if initial.is_none() {
            "Sent sign-in keystrokes via virtual keyboard, but the QEMU guest agent was unavailable to verify unlock.".into()
        } else {
            "Sent sign-in keystrokes via virtual keyboard, but no unlocked Linux graphical session was detected.".into()
        },
    })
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
    let m = load_running_guest(&st, &user, id).await?;
    let provider = provider_for(&st, &m.provider)?;

    let resp = match m.os {
        OsFamily::Windows => unlock_windows(&st, &m, provider.as_ref()).await?,
        OsFamily::Linux => unlock_linux(&st, &m, provider.as_ref()).await?,
        OsFamily::MacOs => {
            return Err(LabError::unsupported("Unlocking macOS guests").into());
        }
    };

    audit(
        &st,
        &user,
        "machine.unlock",
        &m,
        serde_json::json!({
            "unlocked": resp.unlocked,
            "method": &resp.method,
        }),
    )
    .await?;

    Ok(ApiJson(resp))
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
    let text = req.text.as_deref().unwrap_or("");
    if req.keys.is_empty() && text.is_empty() {
        return Err(LabError::invalid(
            "Provide at least one key in `keys` or non-empty `text`",
            Some("Example: {\"keys\": [\"Enter\"]} or {\"text\": \"hello\\n\"}."),
        )
        .on_field("keys")
        .into());
    }
    if req.keys.len() > MAX_KEYS_COUNT {
        return Err(LabError::invalid(
            format!("Too many keys (at most {MAX_KEYS_COUNT} chords per request)"),
            None,
        )
        .on_field("keys")
        .into());
    }
    let text_chars = text.chars().count();
    if text_chars > MAX_TEXT_LEN {
        return Err(
            LabError::invalid(format!("Text exceeds {MAX_TEXT_LEN} characters"), None)
                .on_field("text")
                .into(),
        );
    }
    let delay_ms = req.delay_ms.unwrap_or(DEFAULT_KEY_DELAY_MS);
    if delay_ms > MAX_KEY_DELAY_MS {
        return Err(LabError::invalid(
            format!("delay_ms must be between 0 and {MAX_KEY_DELAY_MS}"),
            None,
        )
        .on_field("delay_ms")
        .into());
    }

    // Parse and validate every chord and character before touching the VM.
    let mut chords = Vec::with_capacity(req.keys.len() + text_chars);
    for spec in &req.keys {
        chords.push(keymap::parse_key_chord(spec)?);
    }
    if !text.is_empty() {
        chords.extend(keymap::text_to_keycodes(text)?);
    }

    let m = load_running_guest(&st, &user, id).await?;
    let provider = provider_for(&st, &m.provider)?;

    let pace = if cfg!(test) { 0 } else { u64::from(delay_ms) };
    send_chord_sequence(provider.as_ref(), &m.backend_ref, &chords, pace).await?;

    let events_sent = chords.len() as u32;
    // Never log raw `text` or key names in audit logs (caller may type sensitive input).
    audit(
        &st,
        &user,
        "machine.send_keys",
        &m,
        serde_json::json!({
            "key_count": req.keys.len(),
            "text_len": text_chars,
            "events_sent": events_sent,
        }),
    )
    .await?;

    Ok(ApiJson(SendKeysResponse { events_sent }))
}

async fn mouse_pause(ms: u64) {
    if ms > 0 {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

async fn mouse_click_once(
    provider: &dyn Provider,
    backend_ref: &str,
    button: MouseButton,
) -> LabResult<()> {
    provider
        .send_mouse(
            backend_ref,
            &[MouseInputEvent::Button { button, down: true }],
        )
        .await?;
    mouse_pause(MOUSE_CLICK_HOLD_MS).await;
    provider
        .send_mouse(
            backend_ref,
            &[MouseInputEvent::Button {
                button,
                down: false,
            }],
        )
        .await?;
    Ok(())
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
    // Validate optional screen dimensions pairing upfront.
    let explicit_dims = match (req.screen_width, req.screen_height) {
        (Some(w), Some(h)) => {
            if w == 0 {
                return Err(LabError::invalid("screen_width must be at least 1", None)
                    .on_field("screen_width")
                    .into());
            }
            if h == 0 {
                return Err(LabError::invalid("screen_height must be at least 1", None)
                    .on_field("screen_height")
                    .into());
            }
            Some((w, h))
        }
        (None, None) => None,
        _ => {
            return Err(LabError::invalid(
                "Provide both screen_width and screen_height, or omit both to auto-detect from the display",
                None,
            )
            .on_field("screen_width")
            .into());
        }
    };

    if req.action == MouseAction::Drag && (req.to_x.is_none() || req.to_y.is_none()) {
        return Err(LabError::invalid(
            "Both to_x and to_y are required for drag",
            Some("Provide destination pixel coordinates in to_x and to_y."),
        )
        .on_field("to_x")
        .into());
    }

    let scroll_delta = if req.action == MouseAction::Scroll {
        let Some(delta) = req.scroll_delta else {
            return Err(LabError::invalid(
                "scroll_delta is required for scroll",
                Some("Pass a non-zero integer in -20..=20 (positive = up, negative = down)."),
            )
            .on_field("scroll_delta")
            .into());
        };
        if delta == 0 || !(-MAX_SCROLL_DELTA..=MAX_SCROLL_DELTA).contains(&delta) {
            return Err(LabError::invalid(
                format!("scroll_delta must be non-zero and between -{MAX_SCROLL_DELTA} and {MAX_SCROLL_DELTA}"),
                None,
            )
            .on_field("scroll_delta")
            .into());
        }
        Some(delta)
    } else {
        None
    };

    let m = load_running_guest(&st, &user, id).await?;
    let provider = provider_for(&st, &m.provider)?;

    let (screen_width, screen_height) = if let Some(dims) = explicit_dims {
        dims
    } else {
        let png = provider.screenshot(&m.backend_ref).await?;
        png_dimensions(&png).ok_or_else(|| {
            LabError::backend(
                "Couldn't determine guest screen dimensions from screenshot",
                Some("Pass screen_width and screen_height explicitly."),
            )
        })?
    };

    let tx = scale_to_tablet(req.x, screen_width).map_err(|e| e.on_field("x"))?;
    let ty = scale_to_tablet(req.y, screen_height).map_err(|e| e.on_field("y"))?;
    let drag_target = match req.action {
        MouseAction::Drag => {
            let to_x = req.to_x.unwrap_or(req.x);
            let to_y = req.to_y.unwrap_or(req.y);
            let t2x = scale_to_tablet(to_x, screen_width).map_err(|e| e.on_field("to_x"))?;
            let t2y = scale_to_tablet(to_y, screen_height).map_err(|e| e.on_field("to_y"))?;
            Some((t2x, t2y))
        }
        _ => None,
    };

    // Move to the target coordinate first for every action.
    provider
        .send_mouse(&m.backend_ref, &[MouseInputEvent::AbsMove { x: tx, y: ty }])
        .await?;

    match req.action {
        MouseAction::Move => {}
        MouseAction::Click => {
            mouse_pause(MOUSE_MOVE_SETTLE_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Left).await?;
        }
        MouseAction::RightClick => {
            mouse_pause(MOUSE_MOVE_SETTLE_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Right).await?;
        }
        MouseAction::MiddleClick => {
            mouse_pause(MOUSE_MOVE_SETTLE_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Middle).await?;
        }
        MouseAction::DoubleClick => {
            mouse_pause(MOUSE_MOVE_SETTLE_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Left).await?;
            mouse_pause(MOUSE_DOUBLE_CLICK_GAP_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Left).await?;
        }
        MouseAction::Drag => {
            const STEPS: u32 = 4;
            let (t2x, t2y) = drag_target.unwrap_or((tx, ty));
            mouse_pause(MOUSE_MOVE_SETTLE_MS).await;
            provider
                .send_mouse(
                    &m.backend_ref,
                    &[MouseInputEvent::Button {
                        button: MouseButton::Left,
                        down: true,
                    }],
                )
                .await?;
            mouse_pause(MOUSE_CLICK_HOLD_MS).await;
            for step in 1..=STEPS {
                let ix = (i64::from(tx)
                    + (i64::from(t2x) - i64::from(tx)) * i64::from(step) / i64::from(STEPS))
                    as u32;
                let iy = (i64::from(ty)
                    + (i64::from(t2y) - i64::from(ty)) * i64::from(step) / i64::from(STEPS))
                    as u32;
                provider
                    .send_mouse(&m.backend_ref, &[MouseInputEvent::AbsMove { x: ix, y: iy }])
                    .await?;
                if step < STEPS {
                    mouse_pause(MOUSE_DRAG_STEP_MS).await;
                }
            }
            mouse_pause(MOUSE_DRAG_RELEASE_SETTLE_MS).await;
            provider
                .send_mouse(
                    &m.backend_ref,
                    &[MouseInputEvent::Button {
                        button: MouseButton::Left,
                        down: false,
                    }],
                )
                .await?;
        }
        MouseAction::Scroll => {
            let delta = scroll_delta.unwrap_or(0);
            let button = if delta > 0 {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };
            let ticks = delta.unsigned_abs();
            mouse_pause(MOUSE_MOVE_SETTLE_MS).await;
            for i in 0..ticks {
                provider
                    .send_mouse(
                        &m.backend_ref,
                        &[
                            MouseInputEvent::Button { button, down: true },
                            MouseInputEvent::Button {
                                button,
                                down: false,
                            },
                        ],
                    )
                    .await?;
                if i + 1 < ticks {
                    mouse_pause(MOUSE_SCROLL_GAP_MS).await;
                }
            }
        }
    }

    audit(
        &st,
        &user,
        "machine.mouse",
        &m,
        serde_json::json!({
            "action": req.action,
            "x": req.x,
            "y": req.y,
        }),
    )
    .await?;

    Ok(ApiJson(MouseResponse {
        action: req.action,
        x: req.x,
        y: req.y,
        screen_width,
        screen_height,
    }))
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
    let timeout_secs = req.timeout_secs.unwrap_or(DEFAULT_WAIT_GUEST_TIMEOUT_SECS);
    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
        return Err(LabError::invalid(
            format!("timeout_secs must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}"),
            None,
        )
        .on_field("timeout_secs")
        .into());
    }

    let m = load_running_guest(&st, &user, id).await?;
    let provider = provider_for(&st, &m.provider)?;

    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(u64::from(timeout_secs));
    let poll = Duration::from_millis(WAIT_GUEST_POLL_MS);

    if req.wait_for_reboot {
        let drop_deadline =
            deadline.min(started + Duration::from_millis(WAIT_GUEST_REBOOT_DROP_MS));
        loop {
            if !provider.guest_ping(&m.backend_ref).await? {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= drop_deadline {
                break;
            }
            tokio::time::sleep(poll.min(drop_deadline.saturating_duration_since(now))).await;
        }
    }

    loop {
        if provider.guest_ping(&m.backend_ref).await? {
            return Ok(ApiJson(WaitGuestResponse {
                ready: true,
                elapsed_ms: started.elapsed().as_millis() as u64,
            }));
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(ApiJson(WaitGuestResponse {
                ready: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            }));
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;
    }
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

    let window_filter = req
        .window
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(w) = window_filter
        && w.len() > MAX_UI_WINDOW_FILTER_LEN
    {
        return Err(LabError::invalid(
            format!("window filter exceeds {MAX_UI_WINDOW_FILTER_LEN} bytes"),
            None,
        )
        .on_field("window")
        .into());
    }
    let max_depth = req
        .max_depth
        .unwrap_or(DEFAULT_UI_TREE_MAX_DEPTH)
        .clamp(MIN_UI_TREE_MAX_DEPTH, MAX_UI_TREE_MAX_DEPTH);
    let max_elements = req
        .max_elements
        .unwrap_or(DEFAULT_UI_TREE_MAX_ELEMENTS)
        .clamp(MIN_UI_TREE_MAX_ELEMENTS, MAX_UI_TREE_MAX_ELEMENTS);

    let m = load_running_guest(&st, &user, id).await?;
    let provider = provider_for(&st, &m.provider)?;

    let (shell, script) = match m.os {
        OsFamily::Windows => (
            ExecShell::PowerShell,
            build_windows_ui_tree_script(window_filter, max_depth, max_elements),
        ),
        OsFamily::Linux | OsFamily::MacOs => (
            ExecShell::Sh,
            build_linux_ui_tree_script(window_filter, max_depth, max_elements),
        ),
    };

    let out = match crate::guest_session::run_interactive_script(
        &st,
        &m,
        provider.as_ref(),
        shell,
        &script,
        Duration::from_secs(30),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(crate::guest::explain_no_agent(&st, &m, e).await.into()),
    };

    let mut resp = parse_ui_tree_output(&out.stdout, &out.stderr, out.exit_code)?;
    if resp.elements.len() > max_elements as usize {
        resp.elements.truncate(max_elements as usize);
        resp.truncated = true;
    }

    audit(
        &st,
        &user,
        "machine.ui_tree",
        &m,
        serde_json::json!({
            "window_count": resp.windows.len(),
            "element_count": resp.elements.len(),
            "truncated": resp.truncated,
        }),
    )
    .await?;

    Ok(ApiJson(resp))
}

fn parse_ui_tree_output(stdout: &str, stderr: &str, exit_code: i32) -> LabResult<UiTreeResponse> {
    let Some(json_str) = stdout
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(UITREE_JSON_PREFIX))
    else {
        let detail = stderr.trim();
        let msg = if detail.is_empty() {
            format!("UI tree inspection failed inside guest (exit {exit_code})")
        } else {
            format!("UI tree inspection failed inside guest: {detail}")
        };
        return Err(LabError::backend(
            msg,
            Some("Ensure the guest desktop is unlocked (call guest_unlock first) and try again."),
        ));
    };
    serde_json::from_str::<UiTreeResponse>(json_str).map_err(|e| {
        LabError::backend(format!("Unreadable UI tree response from guest: {e}"), None)
    })
}

fn build_windows_ui_tree_script(
    window_filter: Option<&str>,
    max_depth: u32,
    max_elements: u32,
) -> String {
    let filter_b64 = B64.encode(window_filter.unwrap_or("").as_bytes());
    format!(
        r#"$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class TestlabWin32 {{
    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();
}}
"@ -ErrorAction SilentlyContinue

$filter = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{filter_b64}')).Trim()
$maxDepth = {max_depth}
$maxElements = {max_elements}
$fgHwnd = [int64][TestlabWin32]::GetForegroundWindow()

$interactiveTypes = @(
    'Button','Edit','CheckBox','RadioButton','ComboBox','MenuItem','TabItem',
    'ListItem','TreeItem','Hyperlink','SplitButton','Slider','Document','DataItem','Text'
)

$root = [System.Windows.Automation.AutomationElement]::RootElement
$trueCond = [System.Windows.Automation.Condition]::TrueCondition
$topNodes = $root.FindAll([System.Windows.Automation.TreeScope]::Children, $trueCond)

$windows = New-Object System.Collections.ArrayList
$scanTargets = New-Object System.Collections.ArrayList

for ($i = 0; $i -lt $topNodes.Count; $i++) {{
    $w = $topNodes.Item($i)
    try {{
        if ($w.Current.IsOffscreen) {{ continue }}
        $rect = $w.Current.BoundingRectangle
        if ($rect.IsEmpty -or [double]::IsInfinity($rect.Width) -or [double]::IsNaN($rect.Width) -or $rect.Width -le 0 -or $rect.Height -le 0) {{ continue }}
        $title = [string]$w.Current.Name
        if ([string]::IsNullOrWhiteSpace($title)) {{ continue }}
        if ($filter -ne '' -and $title.IndexOf($filter, [StringComparison]::OrdinalIgnoreCase) -lt 0) {{ continue }}
        $cls = [string]$w.Current.ClassName
        $procName = $null
        try {{
            $pidVal = $w.Current.ProcessId
            if ($pidVal -gt 0) {{ $procName = (Get-Process -Id $pidVal -ErrorAction SilentlyContinue).ProcessName }}
        }} catch {{}}
        $x = [int][Math]::Round($rect.X)
        $y = [int][Math]::Round($rect.Y)
        $rw = [int][Math]::Round($rect.Width)
        $rh = [int][Math]::Round($rect.Height)
        $isActive = ([int64]$w.Current.NativeWindowHandle -eq $fgHwnd) -and ($fgHwnd -ne 0)
        [void]$windows.Add([ordered]@{{
            title = $title
            class_name = if ([string]::IsNullOrEmpty($cls)) {{ $null }} else {{ $cls }}
            process_name = if ([string]::IsNullOrEmpty($procName)) {{ $null }} else {{ $procName }}
            x = $x
            y = $y
            width = $rw
            height = $rh
            center_x = [int]($x + [Math]::Floor($rw / 2))
            center_y = [int]($y + [Math]::Floor($rh / 2))
            active = $isActive
        }})
        [void]$scanTargets.Add(@{{ el = $w; active = $isActive }})
    }} catch {{}}
}}

$orderedTargets = @($scanTargets | Sort-Object -Property @{{ Expression = {{ $_.active }}; Descending = $true }})
$elements = New-Object System.Collections.ArrayList
$truncated = $false
$walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker

foreach ($target in $orderedTargets) {{
    if ($elements.Count -ge $maxElements) {{ $truncated = $true; break }}
    $queue = New-Object System.Collections.Queue
    $queue.Enqueue(@{{ el = $target.el; depth = 0 }})
    while ($queue.Count -gt 0) {{
        $item = $queue.Dequeue()
        $node = $item.el
        $depth = $item.depth
        if ($depth -gt 0) {{
            try {{
                if (-not $node.Current.IsOffscreen) {{
                    $rect = $node.Current.BoundingRectangle
                    if (-not $rect.IsEmpty -and -not [double]::IsInfinity($rect.Width) -and -not [double]::IsNaN($rect.Width) -and $rect.Width -gt 0 -and $rect.Height -gt 0) {{
                        $ct = ([string]$node.Current.ControlType.ProgrammaticName) -replace '^ControlType\.', ''
                        $name = [string]$node.Current.Name
                        $aid = [string]$node.Current.AutomationId
                        if (($interactiveTypes -contains $ct) -and (-not [string]::IsNullOrWhiteSpace($name) -or -not [string]::IsNullOrWhiteSpace($aid))) {{
                            if ($elements.Count -ge $maxElements) {{
                                $truncated = $true
                                break
                            }}
                            $x = [int][Math]::Round($rect.X)
                            $y = [int][Math]::Round($rect.Y)
                            $rw = [int][Math]::Round($rect.Width)
                            $rh = [int][Math]::Round($rect.Height)
                            [void]$elements.Add([ordered]@{{
                                name = $name
                                control_type = $ct
                                automation_id = if ([string]::IsNullOrEmpty($aid)) {{ $null }} else {{ $aid }}
                                x = $x
                                y = $y
                                width = $rw
                                height = $rh
                                center_x = [int]($x + [Math]::Floor($rw / 2))
                                center_y = [int]($y + [Math]::Floor($rh / 2))
                                enabled = [bool]$node.Current.IsEnabled
                            }})
                        }}
                    }}
                }}
            }} catch {{}}
        }}
        if ($depth -lt $maxDepth) {{
            try {{
                $child = $walker.GetFirstChild($node)
                while ($null -ne $child) {{
                    $queue.Enqueue(@{{ el = $child; depth = $depth + 1 }})
                    $child = $walker.GetNextSibling($child)
                }}
            }} catch {{}}
        }}
    }}
}}

$result = [ordered]@{{
    windows = @($windows)
    elements = @($elements)
    truncated = $truncated
}}
Write-Output ('{UITREE_JSON_PREFIX}' + ($result | ConvertTo-Json -Depth 5 -Compress))
"#
    )
}

fn build_linux_ui_tree_script(
    window_filter: Option<&str>,
    max_depth: u32,
    max_elements: u32,
) -> String {
    let filter_b64 = B64.encode(window_filter.unwrap_or("").as_bytes());
    format!(
        r#"if ! command -v python3 >/dev/null 2>&1; then
  printf '{UITREE_JSON_PREFIX}{{"windows":[],"elements":[],"truncated":false}}\n'
  exit 0
fi
FILTER_B64='{filter_b64}' MAX_DEPTH='{max_depth}' MAX_ELEMENTS='{max_elements}' python3 - <<'PY'
import base64, json, os, re, shutil, subprocess
from collections import deque

flt = base64.b64decode(os.environ.get("FILTER_B64", "")).decode("utf-8", "replace").strip().lower()
max_depth = int(os.environ.get("MAX_DEPTH", "3"))
max_elements = int(os.environ.get("MAX_ELEMENTS", "150"))

def run(cmd):
    try:
        r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=5)
        return r.stdout if r.returncode == 0 else ""
    except Exception:
        return ""

active_wid = None
if shutil.which("xprop"):
    out = run(["xprop", "-root", "_NET_ACTIVE_WINDOW"])
    m = re.search(r"0x[0-9a-fA-F]+", out)
    if m:
        try:
            active_wid = int(m.group(0), 16)
        except ValueError:
            pass

windows = []
if shutil.which("wmctrl"):
    for line in run(["wmctrl", "-lGp"]).splitlines():
        parts = line.split(None, 8)
        if len(parts) < 9:
            continue
        wid_s, _desk, pid_s, xs, ys, ws, hs, _host, title = parts
        try:
            wid = int(wid_s, 16)
            x, y, w, h = int(xs), int(ys), int(ws), int(hs)
        except ValueError:
            continue
        if w <= 0 or h <= 0:
            continue
        if flt and flt not in title.lower():
            continue
        proc = None
        try:
            with open(f"/proc/{{int(pid_s)}}/comm", "r") as f:
                proc = f.read().strip() or None
        except Exception:
            pass
        windows.append({{
            "title": title,
            "class_name": None,
            "process_name": proc,
            "x": x, "y": y, "width": w, "height": h,
            "center_x": x + w // 2, "center_y": y + h // 2,
            "active": (active_wid is not None and wid == active_wid),
        }})
elif shutil.which("xdotool"):
    for wid_s in run(["xdotool", "search", "--onlyvisible", "--name", ""]).splitlines():
        wid_s = wid_s.strip()
        if not wid_s:
            continue
        title = run(["xdotool", "getwindowname", wid_s]).strip()
        if not title or (flt and flt not in title.lower()):
            continue
        geom = run(["xdotool", "getwindowgeometry", "--shell", wid_s])
        vals = dict(line.split("=", 1) for line in geom.splitlines() if "=" in line)
        try:
            x, y, w, h = int(vals["X"]), int(vals["Y"]), int(vals["WIDTH"]), int(vals["HEIGHT"])
        except Exception:
            continue
        if w <= 0 or h <= 0:
            continue
        try:
            wid = int(wid_s)
        except ValueError:
            wid = -1
        windows.append({{
            "title": title,
            "class_name": None,
            "process_name": None,
            "x": x, "y": y, "width": w, "height": h,
            "center_x": x + w // 2, "center_y": y + h // 2,
            "active": (active_wid is not None and wid == active_wid),
        }})

elements = []
truncated = False
try:
    import pyatspi
    desktop = pyatspi.Registry.getDesktop(0)
    interesting = {{
        "push button", "toggle button", "check box", "radio button", "combo box",
        "menu item", "page tab", "list item", "tree item", "link", "text",
        "entry", "password text", "slider", "spin button", "table cell", "label",
    }}
    q = deque()
    for app in desktop:
        if app is None:
            continue
        for win in app:
            if win is None:
                continue
            wname = (win.name or "").strip()
            if flt and flt not in wname.lower():
                continue
            q.append((win, 0))
    while q:
        node, depth = q.popleft()
        if depth > 0:
            try:
                role = (node.getRoleName() or "").lower()
                name = (node.name or "").strip()
                if role in interesting and name:
                    comp = node.queryComponent()
                    ext = comp.getExtents(pyatspi.DESKTOP_COORDS)
                    if ext.width > 0 and ext.height > 0:
                        if len(elements) >= max_elements:
                            truncated = True
                            break
                        st = node.getState()
                        elements.append({{
                            "name": name,
                            "control_type": role,
                            "automation_id": None,
                            "x": int(ext.x), "y": int(ext.y),
                            "width": int(ext.width), "height": int(ext.height),
                            "center_x": int(ext.x + ext.width // 2),
                            "center_y": int(ext.y + ext.height // 2),
                            "enabled": bool(st.contains(pyatspi.STATE_ENABLED)),
                        }})
            except Exception:
                pass
        if depth < max_depth:
            try:
                for child in node:
                    if child is not None:
                        q.append((child, depth + 1))
            except Exception:
                pass
except Exception:
    pass

print("{UITREE_JSON_PREFIX}" + json.dumps({{
    "windows": windows,
    "elements": elements,
    "truncated": truncated,
}}, separators=(",", ":")))
PY
"#
    )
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
    match req.action {
        ClipboardAction::Get => {
            if req.paste == Some(true) {
                return Err(LabError::invalid(
                    "`paste` cannot be true when action is `get`",
                    Some("Use action: \"set\" with paste: true to write and paste clipboard text."),
                )
                .on_field("paste")
                .into());
            }
            if req.text.is_some() {
                return Err(LabError::invalid(
                    "Do not pass `text` when action is `get`",
                    Some("Remove `text`, or use action: \"set\"."),
                )
                .on_field("text")
                .into());
            }
        }
        ClipboardAction::Set => {
            let Some(ref text) = req.text else {
                return Err(LabError::invalid(
                    "`text` is required when action is `set`",
                    Some("Provide UTF-8 text (up to 64 KiB) to write to the clipboard."),
                )
                .on_field("text")
                .into());
            };
            if text.len() > MAX_CLIPBOARD_BYTES {
                return Err(LabError::invalid(
                    format!("Clipboard text exceeds the {MAX_CLIPBOARD_BYTES}-byte (64 KiB) limit"),
                    None,
                )
                .on_field("text")
                .into());
            }
        }
    }

    let m = load_running_guest(&st, &user, id).await?;
    let provider = provider_for(&st, &m.provider)?;

    let (shell, script) = match (m.os, req.action) {
        (OsFamily::Windows, ClipboardAction::Get) => {
            (ExecShell::PowerShell, build_windows_clipboard_get_script())
        }
        (OsFamily::Windows, ClipboardAction::Set) => (
            ExecShell::PowerShell,
            build_windows_clipboard_set_script(req.text.as_deref().unwrap_or("")),
        ),
        (OsFamily::Linux | OsFamily::MacOs, ClipboardAction::Get) => {
            (ExecShell::Sh, build_linux_clipboard_get_script())
        }
        (OsFamily::Linux | OsFamily::MacOs, ClipboardAction::Set) => (
            ExecShell::Sh,
            build_linux_clipboard_set_script(req.text.as_deref().unwrap_or("")),
        ),
    };

    let out = match crate::guest_session::run_interactive_script(
        &st,
        &m,
        provider.as_ref(),
        shell,
        &script,
        Duration::from_secs(20),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(crate::guest::explain_no_agent(&st, &m, e).await.into()),
    };

    if out.exit_code != 0 {
        // Never echo clipboard text in error messages; only include safe tool diagnostics.
        return Err(LabError::backend(
            format!("Clipboard operation failed inside guest (exit {})", out.exit_code),
            Some("Ensure the guest desktop is unlocked (call guest_unlock first) and a clipboard utility (wl-clipboard/xclip/xsel on Linux) is available."),
        )
        .into());
    }

    let (resp_text, text_len, pasted) = match req.action {
        ClipboardAction::Get => {
            let text = parse_clipboard_get_output(&out.stdout)?;
            let len = text.len();
            (Some(text), len, false)
        }
        ClipboardAction::Set => {
            let len = req.text.as_ref().map_or(0, String::len);
            let do_paste = req.paste.unwrap_or(false);
            if do_paste {
                mouse_pause(CLIPBOARD_PASTE_SETTLE_MS).await;
                provider
                    .send_key(&m.backend_ref, &[keycode::LEFTCTRL, keycode::V])
                    .await?;
            }
            (None, len, do_paste)
        }
    };

    audit(
        &st,
        &user,
        "machine.clipboard",
        &m,
        serde_json::json!({
            "action": req.action,
            "text_len": text_len,
            "pasted": pasted,
        }),
    )
    .await?;

    Ok(ApiJson(ClipboardResponse {
        action: req.action,
        text: resp_text,
        pasted,
    }))
}

fn build_windows_clipboard_get_script() -> String {
    format!(
        r"$ErrorActionPreference = 'Stop'
$raw = Get-Clipboard -Raw -ErrorAction SilentlyContinue
if ($null -eq $raw) {{ $raw = '' }}
$bytes = [Text.Encoding]::UTF8.GetBytes([string]$raw)
if ($bytes.Length -gt {MAX_CLIPBOARD_BYTES}) {{
    $bytes = $bytes[0..({MAX_CLIPBOARD_BYTES} - 1)]
}}
Write-Output ('{CLIPBOARD_B64_PREFIX}' + [Convert]::ToBase64String($bytes))
"
    )
}

fn build_windows_clipboard_set_script(text: &str) -> String {
    let b64 = B64.encode(text.as_bytes());
    format!(
        r"$ErrorActionPreference = 'Stop'
$text = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}'))
if ($text.Length -eq 0) {{
    Set-Clipboard -Value $null
}} else {{
    Set-Clipboard -Value $text
}}
"
    )
}

fn build_linux_clipboard_get_script() -> String {
    format!(
        r#"if [ -n "${{WAYLAND_DISPLAY:-}}" ] && command -v wl-paste >/dev/null 2>&1; then
  DATA=$(wl-paste -n 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n')
elif command -v xclip >/dev/null 2>&1; then
  DATA=$(xclip -selection clipboard -out 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n')
elif command -v xsel >/dev/null 2>&1; then
  DATA=$(xsel --clipboard --output 2>/dev/null | head -c {MAX_CLIPBOARD_BYTES} | base64 | tr -d '\r\n')
else
  exit 127
fi
printf '{CLIPBOARD_B64_PREFIX}%s\n' "$DATA"
"#
    )
}

fn build_linux_clipboard_set_script(text: &str) -> String {
    let b64 = B64.encode(text.as_bytes());
    format!(
        r#"if [ -n "${{WAYLAND_DISPLAY:-}}" ] && command -v wl-copy >/dev/null 2>&1; then
  printf '%s' '{b64}' | base64 -d | wl-copy >/dev/null 2>&1
elif command -v xclip >/dev/null 2>&1; then
  printf '%s' '{b64}' | base64 -d | xclip -selection clipboard -in >/dev/null 2>&1
elif command -v xsel >/dev/null 2>&1; then
  printf '%s' '{b64}' | base64 -d | xsel --clipboard --input >/dev/null 2>&1
else
  exit 127
fi
"#
    )
}

fn parse_clipboard_get_output(stdout: &str) -> LabResult<String> {
    let Some(b64) = stdout
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(CLIPBOARD_B64_PREFIX))
    else {
        return Err(LabError::backend(
            "Guest clipboard read did not return a valid payload",
            Some("Ensure the guest desktop is unlocked (call guest_unlock first) and try again."),
        ));
    };
    let mut bytes = B64
        .decode(b64)
        .map_err(|_| LabError::backend("Guest clipboard returned invalid base64", None))?;
    if bytes.len() > MAX_CLIPBOARD_BYTES {
        bytes.truncate(MAX_CLIPBOARD_BYTES);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_command_redacts_secrets_and_truncates() {
        assert_eq!(
            preview_command(
                "curl",
                &[
                    "-H".into(),
                    "Authorization=BearerSecret".into(),
                    "--password".into(),
                    "hunter2".into(),
                    "https://example.com".into(),
                ],
                false
            ),
            "curl -H Authorization=[REDACTED] --password [REDACTED] https://example.com"
        );
        assert_eq!(
            preview_command("TOKEN=abc123 ./install.sh -d mycode", &[], true),
            "TOKEN=[REDACTED] ./install.sh -d mycode"
        );
        let long = "echo ".to_owned() + &"a".repeat(200);
        let preview = preview_command(&long, &[], true);
        assert!(preview.ends_with('…'));
        assert_eq!(preview.chars().count(), AUDIT_COMMAND_PREVIEW_CHARS + 1);
    }

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        let s = "héllo".to_owned(); // 'é' is 2 bytes: bytes 1..3
        let (out, trunc) = truncate_utf8(s, 2);
        assert!(trunc);
        assert_eq!(out, "h");
    }
}
