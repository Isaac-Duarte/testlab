//! Guest file push and pull services.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{
    GuestPullFileRequest, GuestPullFileResponse, GuestPushFileRequest, LabError, LabResult,
};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

use super::load_running_guest;
use crate::auth::CurrentUser;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

/// Maximum decoded file size for guest file push and pull (16 MiB).
pub(crate) const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Default byte cap for `POST /api/machines/{id}/files/pull` (4 MiB).
pub(crate) const DEFAULT_PULL_MAX_BYTES: u32 = 4 * 1024 * 1024;

/// Axum body limit for `POST /api/machines/{id}/files/push` (fits 16 MiB base64 + JSON envelope).
pub(crate) const PUSH_BODY_LIMIT_BYTES: usize = 24 * 1024 * 1024;

const MAX_PATH_LEN: usize = 4096;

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

/// Write a base64-encoded file into a running guest via the guest agent (max 16 MiB decoded).
pub(crate) async fn push_file(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &GuestPushFileRequest,
) -> LabResult<()> {
    validate_guest_path(&req.path)?;
    // Reject absurdly large base64 strings before allocating the decode buffer.
    let max_b64_len = (MAX_FILE_BYTES / 3 + 2) * 4 + 1024;
    if req.content_base64.len() > max_b64_len {
        return Err(LabError::invalid(
            format!("File exceeds the {} MiB limit", MAX_FILE_BYTES >> 20),
            None,
        )
        .on_field("content_base64"));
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
        .on_field("content_base64"));
    }

    let m = load_running_guest(st, user, id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let dir = tempfile::tempdir().map_err(crate::error::internal)?;
    let local = dir.path().join("payload");
    tokio::fs::write(&local, &bytes)
        .await
        .map_err(crate::error::internal)?;

    let written = match provider.push_file(&m.backend_ref, &local, &req.path).await {
        Ok(n) => n,
        Err(e) => return Err(crate::guest::explain_no_agent(st, &m, e).await),
    };

    audit(
        st,
        user,
        "machine.file_push",
        &m,
        serde_json::json!({
            "path": &req.path,
            "size_bytes": written,
        }),
    )
    .await?;

    Ok(())
}

/// Read a file from a running guest via the guest agent, returning base64 contents.
pub(crate) async fn pull_file(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &GuestPullFileRequest,
) -> LabResult<GuestPullFileResponse> {
    validate_guest_path(&req.path)?;
    let max_bytes = req.max_bytes.unwrap_or(DEFAULT_PULL_MAX_BYTES);
    let max_allowed = MAX_FILE_BYTES as u32;
    if !(1..=max_allowed).contains(&max_bytes) {
        return Err(LabError::invalid(
            format!("max_bytes must be between 1 and {max_allowed}"),
            None,
        )
        .on_field("max_bytes"));
    }

    let m = load_running_guest(st, user, id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let dir = tempfile::tempdir().map_err(crate::error::internal)?;
    let local = dir.path().join("pulled");
    if let Err(e) = provider.pull_file(&m.backend_ref, &req.path, &local).await {
        return Err(crate::guest::explain_no_agent(st, &m, e).await);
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
        st,
        user,
        "machine.file_pull",
        &m,
        serde_json::json!({
            "path": &req.path,
            "size_bytes": size_bytes,
            "truncated": truncated,
        }),
    )
    .await?;

    Ok(GuestPullFileResponse {
        content_base64,
        size_bytes,
        truncated,
    })
}
