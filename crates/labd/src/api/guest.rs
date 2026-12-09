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
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{
    GuestExecRequest, GuestExecResponse, GuestPullFileRequest, GuestPullFileResponse,
    GuestPushFileRequest, LabError, LabResult, Machine, MachineState, OsFamily,
};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult};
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
    if req.shell && !req.args.is_empty() {
        return Err(LabError::invalid(
            "Do not pass `args` when `shell` is true",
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
    let provider = provider_for(&st, &m.provider)?;

    let (program, args): (&str, Vec<String>) = if req.shell {
        match m.os {
            OsFamily::Windows => (
                crate::images::golden::POWERSHELL,
                vec![
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-Command".into(),
                    req.command.clone(),
                ],
            ),
            OsFamily::Linux | OsFamily::MacOs => {
                ("/bin/sh", vec!["-lc".into(), req.command.clone()])
            }
        }
    } else {
        (req.command.as_str(), req.args.clone())
    };

    let out = match provider
        .exec(
            &m.backend_ref,
            program,
            &args,
            Some(Duration::from_secs(u64::from(timeout_secs))),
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
            "command": preview_command(&req.command, &req.args, req.shell),
            "shell": req.shell,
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

/// Capture a PNG screenshot of a running machine's graphical display.
#[utoipa::path(
    get,
    path = "/api/machines/{id}/screenshot",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses(
        (status = 200, content_type = "image/png", body = Vec<u8>),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared, or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is archived or not running"),
    )
)]
pub async fn screenshot(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<impl IntoResponse> {
    let m = load_running_guest(&st, &user, id).await?;
    let provider = provider_for(&st, &m.provider)?;
    let png = provider.screenshot(&m.backend_ref).await?;
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        png,
    ))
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
