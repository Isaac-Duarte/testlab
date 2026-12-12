//! Console session recordings API:
//!
//! * `GET /api/machines/{id}/recordings` — list recordings for a machine (newest first).
//! * `GET /api/recordings/{id}/stream` — stream a `.guac` file for `Guacamole.SessionRecording`
//!   playback or download (`?download=1`), with HTTP `Range` support (human session only;
//!   owner, admin, or shared-machine member).
//! * `DELETE /api/recordings/{id}` — delete a recording file and DB row (owner or admin,
//!   human session only).

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use lab_core::{ConsoleRecording, LabError, LabResult};
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use utoipa::IntoParams;
use uuid::Uuid;

use crate::api::console::can_open_console;
use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::services::machines::{audit, can_manage, load_visible};
use crate::state::AppState;

/// Streaming chunk size for `.guac` playback/download responses (64 KiB).
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Deterministic `.guac` file path for `recording_id` inside `<data_dir>/recordings/`.
pub fn recording_file_path(st: &AppState, recording_id: Uuid) -> PathBuf {
    st.config
        .recordings_dir()
        .join(format!("{recording_id}.guac"))
}

/// Deterministic JSONL trajectory sidecar path paired with `recording_id` inside `<data_dir>/recordings/`.
pub fn trajectory_file_path(st: &AppState, recording_id: Uuid) -> PathBuf {
    st.config
        .recordings_dir()
        .join(format!("{recording_id}.jsonl"))
}

/// Resolve and verify that a stored recording file path stays strictly inside
/// `<data_dir>/recordings/` (defending against path traversal or tampered DB paths).
fn verified_recording_path(st: &AppState, recording_id: Uuid) -> LabResult<PathBuf> {
    let dir = st.config.recordings_dir();
    let expected = recording_file_path(st, recording_id);
    if expected.parent() != Some(dir.as_path()) {
        return Err(LabError::not_found("That recording"));
    }
    Ok(expected)
}

/// Sanitize a machine name for use in a `Content-Disposition` filename.
fn safe_download_filename(machine_name: &str, recording_id: Uuid) -> String {
    let clean: String = machine_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    let base = clean.trim_matches(['-', '.']);
    let prefix = if base.is_empty() { "console" } else { base };
    let short_id = &recording_id.simple().to_string()[..8];
    format!("{prefix}-{short_id}.guac")
}

/// Parse a single HTTP `Range: bytes=<start>-<end>` header against a file of `total` bytes.
///
/// Returns `Ok(None)` if no `Range` header is present, `Ok(Some((start, end_inclusive)))` for
/// a valid satisfiable single range, or `Err(())` for an unsatisfiable/malformed byte range.
fn parse_byte_range(headers: &HeaderMap, total: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(raw) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return Ok(None);
    };
    let spec = raw.trim().strip_prefix("bytes=").ok_or(())?;
    // Multi-range requests are not needed; treat only single range specs.
    if spec.contains(',') || total == 0 {
        return Err(());
    }
    let (start_s, end_s) = spec.split_once('-').ok_or(())?;
    if start_s.is_empty() {
        // Suffix byte range: `bytes=-N`
        let suffix: u64 = end_s.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        let start = total.saturating_sub(suffix);
        return Ok(Some((start, total - 1)));
    }
    let start: u64 = start_s.parse().map_err(|_| ())?;
    if start >= total {
        return Err(());
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        let e: u64 = end_s.parse().map_err(|_| ())?;
        if e < start {
            return Err(());
        }
        e.min(total - 1)
    };
    Ok(Some((start, end)))
}

#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct StreamRecordingQuery {
    /// When `true`, send `Content-Disposition: attachment` to trigger a file download.
    #[serde(default)]
    pub download: bool,
}

/// List recorded console sessions for a machine, newest first.
#[utoipa::path(get, path = "/api/machines/{id}/recordings", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses(
        (status = 200, body = Vec<ConsoleRecording>),
        (status = 404, body = lab_core::ApiError),
    ))]
pub async fn list_recordings(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Vec<ConsoleRecording>>> {
    let _m = load_visible(&st, &user, id).await?;
    let list = db::list_machine_recordings(&st.db, id).await?;
    Ok(ApiJson(list))
}

/// Stream a recorded `.guac` session for in-browser playback or download.
///
/// Restricted to human browser sessions and callers permitted to open the machine's console
/// (owner, admin, or any member when the machine is shared). Supports HTTP `Range` requests.
#[utoipa::path(get, path = "/api/recordings/{id}/stream", tag = "machines",
    params(
        ("id" = Uuid, Path, description = "Recording id"),
        StreamRecordingQuery,
    ),
    responses(
        (status = 200, description = "Raw Guacamole protocol recording (.guac)", content_type = "application/octet-stream"),
        (status = 206, description = "Partial .guac byte range", content_type = "application/octet-stream"),
        (status = 403, body = lab_core::ApiError, description = "Human session required, or private machine"),
        (status = 404, body = lab_core::ApiError, description = "Recording not found"),
        (status = 416, description = "Requested byte range not satisfiable"),
    ))]
pub async fn stream_recording(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<StreamRecordingQuery>,
    headers: HeaderMap,
) -> AppResult<Response> {
    user.require_human_session()?;
    let (rec, _stored_path) = db::get_recording(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That recording"))?;
    let m = db::get_machine(&st.db, rec.machine_id)
        .await?
        .ok_or_else(|| LabError::not_found("That machine"))?;
    if !can_open_console(&user, &m) {
        return Err(LabError::forbidden(
            format!(
                "Only {} (the owner) or an admin can view recordings of {}; it isn't shared",
                m.owner_login, m.name
            ),
            Some(&format!(
                "Ask {} to share it, or create your own machine.",
                m.owner_login
            )),
        )
        .into());
    }

    let path = verified_recording_path(&st, rec.id)?;
    let mut file = tokio::fs::File::open(&path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            LabError::not_found("The recording file on disk")
        } else {
            LabError::backend(
                format!("Couldn't open recording file: {e}"),
                Some("Ask an admin to check the host's data folder permissions."),
            )
        }
    })?;
    let total = file
        .metadata()
        .await
        .map_err(|e| LabError::backend(format!("Couldn't inspect recording file: {e}"), None))?
        .len();

    let (status, start, len, content_range) = match parse_byte_range(&headers, total) {
        Ok(None) => (StatusCode::OK, 0u64, total, None),
        Ok(Some((start, end))) => {
            let len = end - start + 1;
            let cr = format!("bytes {start}-{end}/{total}");
            (StatusCode::PARTIAL_CONTENT, start, len, Some(cr))
        }
        Err(()) => {
            let mut resp = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total}")) {
                resp.headers_mut().insert(header::CONTENT_RANGE, v);
            }
            return Ok(resp);
        }
    };

    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|e| LabError::backend(format!("Couldn't seek recording file: {e}"), None))?;
    }

    let body_stream = stream::try_unfold((file, len), |(mut f, remaining)| async move {
        if remaining == 0 {
            return Ok::<_, std::io::Error>(None);
        }
        let to_read = (remaining as usize).min(STREAM_CHUNK_BYTES);
        let mut buf = vec![0u8; to_read];
        let n = f.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.truncate(n);
        Ok(Some((
            axum::body::Bytes::from(buf),
            (f, remaining - n as u64),
        )))
    });

    let filename = safe_download_filename(&rec.machine_name, rec.id);
    let disposition = if q.download {
        format!("attachment; filename=\"{filename}\"")
    } else {
        format!("inline; filename=\"{filename}\"")
    };

    let mut resp = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(Body::from_stream(body_stream))
        .map_err(|e| LabError::Other(e.to_string().into()))?;
    if let Some(cr) = content_range
        && let Ok(v) = HeaderValue::from_str(&cr)
    {
        resp.headers_mut().insert(header::CONTENT_RANGE, v);
    }
    Ok(resp)
}

/// Delete a console recording (owner of the machine or admin; human session only).
#[utoipa::path(delete, path = "/api/recordings/{id}", tag = "machines",
    params(("id" = Uuid, Path, description = "Recording id")),
    responses(
        (status = 204, description = "Recording deleted"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin or API token"),
        (status = 404, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError, description = "Recording is still in progress"),
    ))]
pub async fn delete_recording(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    let (rec, _stored_path) = db::get_recording(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That recording"))?;
    let m = db::get_machine(&st.db, rec.machine_id)
        .await?
        .ok_or_else(|| LabError::not_found("That machine"))?;
    if !can_manage(&user, &m) {
        return Err(LabError::forbidden(
            format!(
                "Only {} (the owner) or an admin can delete recordings of {}",
                m.owner_login, m.name
            ),
            Some(&format!("Ask {} or an admin to delete it.", m.owner_login)),
        )
        .into());
    }
    if st.active_consoles.is_recording_active(rec.id) {
        return Err(LabError::conflict(
            "This recording is still in progress",
            Some("Disconnect the console session first, then delete the recording."),
        )
        .into());
    }

    let path = verified_recording_path(&st, rec.id)?;
    remove_file_if_present(&path).await;
    remove_file_if_present(&trajectory_file_path(&st, rec.id)).await;
    db::delete_recording(&st.db, rec.id).await?;

    if let Err(e) = audit(
        &st,
        &user,
        "recording.delete",
        &m,
        serde_json::json!({
            "recording_id": rec.id,
            "size_bytes": rec.size_bytes,
            "started_by": rec.started_by,
        }),
    )
    .await
    {
        tracing::warn!(error = %e, recording_id = %rec.id, "recording delete audit failed");
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Remove all `.guac` files on disk for `machine_id` (called when deleting a machine).
pub async fn cleanup_machine_recordings(st: &AppState, machine_id: Uuid) {
    let dir = st.config.recordings_dir();
    match db::list_machine_recording_paths(&st.db, machine_id).await {
        Ok(paths) => {
            for raw in paths {
                let p = PathBuf::from(&raw);
                if p.parent() == Some(dir.as_path()) {
                    remove_file_if_present(&p).await;
                    let jsonl = p.with_extension("jsonl");
                    if jsonl.parent() == Some(dir.as_path()) {
                        remove_file_if_present(&jsonl).await;
                    }
                }
            }
        }
        Err(e) => {
            tracing::warn!(machine = %machine_id, error = %e, "couldn't list recordings for machine cleanup");
        }
    }
}

/// Finalize any recordings left with `ended_at IS NULL` after an unclean shutdown.
pub async fn finalize_stale_recordings(st: &AppState) {
    let Ok(stale) = db::list_unfinished_recordings(&st.db).await else {
        return;
    };
    for (rec, _) in stale {
        let Ok(path) = verified_recording_path(st, rec.id) else {
            let _ = db::delete_recording(&st.db, rec.id).await;
            continue;
        };
        match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.len() > 0 => {
                let ended = db::now();
                let dur = (ended - rec.started_at).whole_seconds().max(0) as u64;
                let _ =
                    db::finish_recording(&st.db, rec.id, ended, dur, meta.len(), rec.capped).await;
            }
            _ => {
                remove_file_if_present(&path).await;
                let _ = db::delete_recording(&st.db, rec.id).await;
            }
        }
    }
}

async fn remove_file_if_present(path: &Path) {
    if let Err(e) = tokio::fs::remove_file(path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), error = %e, "couldn't remove recording file");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_range_parsing() {
        let mut h = HeaderMap::new();
        assert_eq!(parse_byte_range(&h, 100), Ok(None));

        h.insert(header::RANGE, HeaderValue::from_static("bytes=0-9"));
        assert_eq!(parse_byte_range(&h, 100), Ok(Some((0, 9))));

        h.insert(header::RANGE, HeaderValue::from_static("bytes=50-"));
        assert_eq!(parse_byte_range(&h, 100), Ok(Some((50, 99))));

        h.insert(header::RANGE, HeaderValue::from_static("bytes=50-999"));
        assert_eq!(parse_byte_range(&h, 100), Ok(Some((50, 99))));

        h.insert(header::RANGE, HeaderValue::from_static("bytes=-20"));
        assert_eq!(parse_byte_range(&h, 100), Ok(Some((80, 99))));

        h.insert(header::RANGE, HeaderValue::from_static("bytes=100-120"));
        assert_eq!(parse_byte_range(&h, 100), Err(()));

        h.insert(header::RANGE, HeaderValue::from_static("bytes=50-10"));
        assert_eq!(parse_byte_range(&h, 100), Err(()));

        h.insert(header::RANGE, HeaderValue::from_static("bytes=0-1,2-3"));
        assert_eq!(parse_byte_range(&h, 100), Err(()));
    }

    #[test]
    fn download_filename_sanitizes_characters() {
        let id = Uuid::nil();
        assert_eq!(
            safe_download_filename("win11 / test\"name", id),
            "win11---test-name-00000000.guac"
        );
        assert_eq!(safe_download_filename("...", id), "console-00000000.guac");
    }
}
