//! Shared 64 MiB resumable multipart (R2) and chunked (`LocalFS`) upload session engine.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt as _;
use lab_core::{
    CompleteUploadRequest, LabError, LabResult, SignPartsRequest, SignPartsResponse, SignedPartUrl,
    StartUploadResponse, UploadMode, UploadPurpose,
};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
use uuid::Uuid;

use crate::artifacts::{
    PRESIGNED_URL_TTL, PendingUploadMeta, UPLOAD_SESSION_TTL, normalize_sha256,
};
use crate::config::ArtifactBackend;
use crate::db::{self, NewUploadSession, UploadSessionRecord, UploadTargetKind};
use crate::error::AppError;
use crate::packs::artifacts as pack_artifacts;
use crate::state::AppState;

use super::json_error;

/// Maximum number of presigned part URLs requested in a single `POST .../parts` call.
const MAX_SIGN_PARTS_BATCH: usize = 100;

/// Cloudflare R2 / S3 single-request `CopyObject` upper bound (5 GiB).
const R2_COPY_OBJECT_LIMIT_BYTES: u64 = 5 << 30;

pub(super) enum UploadOwner {
    Node(String),
    User(Uuid),
}

pub(super) struct StartParams {
    pub(super) owner: UploadOwner,
    pub(super) job_id: Option<Uuid>,
    pub(super) purpose: UploadPurpose,
    pub(super) target_kind: UploadTargetKind,
    pub(super) object_key: String,
    pub(super) expected_sha256: Option<String>,
    pub(super) size_bytes: u64,
    pub(super) admin_error_wording: bool,
    pub(super) pending_meta: PendingUploadMeta,
}

pub(super) async fn start_upload_common(
    st: &AppState,
    params: StartParams,
) -> LabResult<StartUploadResponse> {
    if params.size_bytes == 0 {
        return Err(LabError::invalid(
            "Artifact upload size_bytes must be greater than zero",
            None,
        ));
    }
    let part_size_bytes = st.config.artifacts.part_size_bytes();
    let backend = st.artifacts.backend();
    let upload_id = Uuid::new_v4();
    let expires_at = db::now() + time::Duration::seconds(UPLOAD_SESSION_TTL.as_secs() as i64);

    let (mode, r2_upload_id, staging_path) = match backend {
        ArtifactBackend::R2 => {
            let r2_id = st.artifacts.create_multipart(&params.object_key).await?;
            (UploadMode::PresignedMultipart, Some(r2_id), None)
        }
        ArtifactBackend::LocalFs => {
            let storage_kind = params.target_kind.storage_kind();
            st.storage.reserve_space(
                upload_id,
                storage_kind,
                params.size_bytes,
                "Uploading artifact",
                params.admin_error_wording,
            )?;
            let staging_dir = match st.artifacts.staging_dir(params.target_kind) {
                Ok(d) => d,
                Err(e) => {
                    st.storage.release_reservation(upload_id);
                    return Err(e);
                }
            };
            let part_file = staging_dir.join(format!("{upload_id}.part"));
            if let Err(e) = tokio::fs::File::create(&part_file).await {
                st.storage.release_reservation(upload_id);
                return Err(LabError::backend(
                    format!("Couldn't create staging file {}: {e}", part_file.display()),
                    None,
                ));
            }
            (
                UploadMode::Chunked,
                None,
                Some(part_file.to_string_lossy().into_owned()),
            )
        }
    };

    let (node_id, user_id) = match &params.owner {
        UploadOwner::Node(n) => (Some(n.as_str()), None),
        UploadOwner::User(u) => (None, Some(*u)),
    };

    let insert_res = db::insert_upload_session(
        &st.db,
        &NewUploadSession {
            id: upload_id,
            node_id,
            user_id,
            job_id: params.job_id,
            purpose: params.purpose,
            target_kind: params.target_kind,
            storage_backend: backend,
            object_key: &params.object_key,
            r2_upload_id: r2_upload_id.as_deref(),
            part_size_bytes,
            expected_sha256: params.expected_sha256.as_deref(),
            max_bytes: params.size_bytes,
            staging_path: staging_path.as_deref(),
            expires_at,
        },
    )
    .await;

    if let Err(e) = insert_res {
        if let Some(r2_id) = r2_upload_id.as_deref() {
            let _ = st
                .artifacts
                .abort_multipart(&params.object_key, r2_id)
                .await;
        }
        if let Some(p) = staging_path.as_deref() {
            let _ = tokio::fs::remove_file(p).await;
            st.storage.release_reservation(upload_id);
        }
        return Err(e);
    }

    st.uploads.set_pending_meta(upload_id, params.pending_meta);
    Ok(StartUploadResponse {
        upload_id,
        mode,
        part_size_bytes,
        expires_at,
    })
}

pub(super) async fn load_owned_session(
    st: &AppState,
    upload_id: Uuid,
    owner: &UploadOwner,
    expected_purpose: Option<UploadPurpose>,
) -> LabResult<UploadSessionRecord> {
    let rec = db::get_upload_session(&st.db, upload_id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Upload session {upload_id}")))?;
    if db::now() >= rec.expires_at {
        return Err(LabError::conflict(
            "Upload session has expired",
            Some("Start a new upload session."),
        ));
    }
    match owner {
        UploadOwner::Node(node_id) => {
            if rec.node_id.as_deref() != Some(node_id.as_str()) {
                return Err(LabError::forbidden(
                    "Upload session does not belong to this compute node",
                    None,
                ));
            }
        }
        UploadOwner::User(user_id) => {
            if rec.user_id != Some(*user_id) {
                return Err(LabError::forbidden(
                    "Upload session does not belong to this user",
                    None,
                ));
            }
        }
    }
    if let Some(want) = expected_purpose
        && rec.purpose != want
    {
        return Err(LabError::invalid(
            "Upload session purpose does not match this endpoint",
            None,
        ));
    }
    Ok(rec)
}

pub(super) async fn sign_parts_common(
    st: &AppState,
    session: &UploadSessionRecord,
    req: &SignPartsRequest,
) -> LabResult<SignPartsResponse> {
    if session.storage_backend != ArtifactBackend::R2 {
        return Err(LabError::invalid(
            "Presigned part URLs are only supported in R2 multipart mode",
            Some("Upload chunks via PATCH .../uploads/{id}?offset=<bytes> in LocalFS mode."),
        ));
    }
    let Some(r2_upload_id) = session.r2_upload_id.as_deref() else {
        return Err(LabError::backend(
            "Upload session is missing its R2 multipart upload id",
            None,
        ));
    };
    if req.part_numbers.is_empty() || req.part_numbers.len() > MAX_SIGN_PARTS_BATCH {
        return Err(LabError::invalid(
            format!(
                "part_numbers must contain 1 to {MAX_SIGN_PARTS_BATCH} items (got {})",
                req.part_numbers.len()
            ),
            None,
        ));
    }

    let expires_at =
        OffsetDateTime::now_utc() + time::Duration::seconds(PRESIGNED_URL_TTL.as_secs() as i64);
    let mut parts = Vec::with_capacity(req.part_numbers.len());
    for &part_number in &req.part_numbers {
        let url = st
            .artifacts
            .presign_upload_part(
                &session.object_key,
                r2_upload_id,
                part_number,
                PRESIGNED_URL_TTL,
            )
            .await?;
        parts.push(SignedPartUrl {
            part_number,
            url,
            expires_at,
        });
    }
    Ok(SignPartsResponse { parts })
}

pub(super) async fn patch_chunk_common(
    st: &AppState,
    session: &UploadSessionRecord,
    offset: u64,
    headers: &HeaderMap,
    body: Body,
) -> Result<u64, Response> {
    if session.storage_backend != ArtifactBackend::LocalFs {
        return Err(AppError::from(LabError::invalid(
            "PATCH chunked upload is only used in LocalFS mode",
            Some("Request presigned part URLs via POST .../parts and PUT directly to R2."),
        ))
        .into_response());
    }
    if offset != session.written_bytes {
        let mut resp = json_error(
            StatusCode::CONFLICT,
            "conflict",
            &format!(
                "Chunk offset mismatch: expected offset {}, got {offset}",
                session.written_bytes
            ),
            Some(
                "Query HEAD .../uploads/{id} for the current Upload-Offset and resume from there.",
            ),
        );
        if let Ok(v) = HeaderValue::from_str(&session.written_bytes.to_string()) {
            resp.headers_mut().insert("upload-offset", v);
        }
        return Err(resp);
    }
    if session.staging_path.is_none() {
        return Err(AppError::from(LabError::backend(
            "LocalFS upload session is missing staging_path",
            None,
        ))
        .into_response());
    }
    let expected_chunk_sha = match headers
        .get("x-chunk-sha256")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match normalize_sha256(raw) {
            Ok(hex) => Some(hex),
            Err(e) => return Err(AppError::from(e).into_response()),
        },
        None => None,
    };

    let remaining = session.max_bytes.saturating_sub(offset);
    let max_chunk = session.part_size_bytes.min(remaining);
    if max_chunk == 0 {
        return Err(AppError::from(LabError::invalid(
            "Upload session has already received all expected bytes",
            Some("Call POST .../complete to finalize."),
        ))
        .into_response());
    }

    let mut data = Vec::new();
    let mut hasher = Sha256::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                return Err(AppError::from(LabError::invalid(
                    format!("Chunk stream error: {e}"),
                    Some("Query HEAD .../uploads/{id} and retry this chunk."),
                ))
                .into_response());
            }
        };
        let next_len = (data.len() as u64).saturating_add(chunk.len() as u64);
        if next_len > max_chunk {
            return Err(AppError::from(LabError::invalid(
                format!("Chunk exceeds allowed maximum of {max_chunk} bytes"),
                None,
            ))
            .into_response());
        }
        hasher.update(&chunk);
        data.extend_from_slice(&chunk);
    }
    if data.is_empty() {
        return Err(
            AppError::from(LabError::invalid("Empty upload chunk body", None)).into_response(),
        );
    }

    if let Some(expected_sha) = expected_chunk_sha {
        let actual_sha = hex::encode(hasher.finalize());
        if actual_sha != expected_sha {
            return Err(AppError::from(LabError::invalid(
                format!("Chunk SHA-256 mismatch (expected {expected_sha}, got {actual_sha})"),
                Some("Retry sending this chunk."),
            ))
            .into_response());
        }
    }

    let new_offset = offset.saturating_add(data.len() as u64);

    // Serialize offset validation, staging file write+fsync, and DB CAS per upload_id so
    // concurrent or retried PATCH requests at the same offset cannot overwrite committed bytes.
    let session_lock = st.uploads.session_lock(session.id);
    let _guard = session_lock.lock().await;

    let fresh = match db::get_upload_session(&st.db, session.id).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return Err(json_error(
                StatusCode::CONFLICT,
                "conflict",
                "Upload session is no longer active",
                Some("Start a new upload session if this upload did not finish."),
            ));
        }
        Err(e) => return Err(AppError::from(e).into_response()),
    };
    if db::now() >= fresh.expires_at {
        return Err(AppError::from(LabError::conflict(
            "Upload session has expired",
            Some("Start a new upload session."),
        ))
        .into_response());
    }
    if offset != fresh.written_bytes {
        let mut resp = json_error(
            StatusCode::CONFLICT,
            "conflict",
            &format!(
                "Chunk offset mismatch: expected offset {}, got {offset}",
                fresh.written_bytes
            ),
            Some(
                "Query HEAD .../uploads/{id} for the current Upload-Offset and resume from there.",
            ),
        );
        if let Ok(v) = HeaderValue::from_str(&fresh.written_bytes.to_string()) {
            resp.headers_mut().insert("upload-offset", v);
        }
        return Err(resp);
    }
    if new_offset > fresh.max_bytes {
        return Err(AppError::from(LabError::invalid(
            format!(
                "Chunk exceeds allowed maximum of {} bytes",
                fresh.max_bytes.saturating_sub(offset)
            ),
            None,
        ))
        .into_response());
    }
    let Some(staging_path) = fresh.staging_path.as_deref() else {
        return Err(AppError::from(LabError::backend(
            "LocalFS upload session is missing staging_path",
            None,
        ))
        .into_response());
    };

    let mut file = match tokio::fs::OpenOptions::new()
        .write(true)
        .open(staging_path)
        .await
    {
        Ok(f) => f,
        Err(e) => {
            return Err(AppError::from(LabError::backend(
                format!("Couldn't open staging file {staging_path}: {e}"),
                None,
            ))
            .into_response());
        }
    };
    if let Err(e) = file.seek(std::io::SeekFrom::Start(offset)).await {
        return Err(AppError::from(LabError::backend(
            format!("Couldn't seek staging file {staging_path}: {e}"),
            None,
        ))
        .into_response());
    }
    if let Err(e) = file.write_all(&data).await {
        return Err(AppError::from(LabError::backend(
            format!("Couldn't write staging file {staging_path}: {e}"),
            None,
        ))
        .into_response());
    }
    if let Err(e) = file.sync_data().await {
        return Err(AppError::from(LabError::backend(
            format!("Couldn't sync staging file {staging_path}: {e}"),
            None,
        ))
        .into_response());
    }
    drop(file);

    match db::advance_upload_written_bytes(&st.db, session.id, offset, new_offset).await {
        Ok(true) => {}
        Ok(false) => {
            let current = db::get_upload_session(&st.db, session.id)
                .await
                .ok()
                .flatten()
                .map_or(offset, |s| s.written_bytes);
            let mut resp = json_error(
                StatusCode::CONFLICT,
                "conflict",
                "Concurrent chunk update changed upload offset",
                Some("Query HEAD .../uploads/{id} and resume from Upload-Offset."),
            );
            if let Ok(v) = HeaderValue::from_str(&current.to_string()) {
                resp.headers_mut().insert("upload-offset", v);
            }
            return Err(resp);
        }
        Err(e) => return Err(AppError::from(e).into_response()),
    }

    st.storage
        .update_reservation_remaining(session.id, fresh.max_bytes.saturating_sub(new_offset));
    Ok(new_offset)
}

pub(super) fn head_upload_response(session: &UploadSessionRecord) -> Response {
    let mut resp = StatusCode::OK.into_response();
    if let Ok(v) = HeaderValue::from_str(&session.written_bytes.to_string()) {
        resp.headers_mut().insert("upload-offset", v);
    }
    if let Ok(v) = HeaderValue::from_str(&session.max_bytes.to_string()) {
        resp.headers_mut().insert("x-upload-max-bytes", v);
    }
    resp
}

pub(super) struct FinalizedBlob {
    pub(super) object_key: String,
    pub(super) local_path: Option<PathBuf>,
    pub(super) sha256: String,
    pub(super) size_bytes: u64,
}

pub(super) async fn finalize_upload_blob(
    st: &AppState,
    session: &UploadSessionRecord,
    req: &CompleteUploadRequest,
    final_object_key: String,
    read_only: bool,
    magic_check: Option<(lab_core::MagicCheck, &str)>,
) -> LabResult<FinalizedBlob> {
    let sha256 = normalize_sha256(&req.sha256)?;
    if let Some(expected) = session.expected_sha256.as_deref()
        && !expected.eq_ignore_ascii_case(&sha256)
    {
        return Err(LabError::invalid(
            format!("Uploaded SHA-256 mismatch (expected {expected}, got {sha256})"),
            None,
        ));
    }

    // Serialize finalization with any in-flight PATCH chunks and guard against double-complete.
    let session_lock = st.uploads.session_lock(session.id);
    let _guard = session_lock.lock().await;
    let session = db::get_upload_session(&st.db, session.id)
        .await?
        .ok_or_else(|| {
            LabError::conflict("Upload session was already completed or removed", None)
        })?;
    if db::now() >= session.expires_at {
        return Err(LabError::conflict(
            "Upload session has expired",
            Some("Start a new upload session."),
        ));
    }

    let result = match session.storage_backend {
        ArtifactBackend::R2 => {
            let Some(r2_upload_id) = session.r2_upload_id.as_deref() else {
                return Err(LabError::backend(
                    "Upload session is missing its R2 multipart upload id",
                    None,
                ));
            };
            let size_bytes = st
                .artifacts
                .complete_multipart(
                    &session.object_key,
                    r2_upload_id,
                    &req.parts,
                    session.max_bytes,
                )
                .await?;
            let resolved_key = if session.object_key != final_object_key
                && size_bytes < R2_COPY_OBJECT_LIMIT_BYTES
            {
                st.artifacts
                    .copy(&session.object_key, &final_object_key)
                    .await?;
                let _ = st.artifacts.delete(&session.object_key).await;
                final_object_key
            } else {
                session.object_key.clone()
            };
            let deleted = db::delete_upload_session(&st.db, session.id).await?;
            if deleted.is_none() {
                return Err(LabError::conflict(
                    "Upload session was already completed or removed",
                    None,
                ));
            }
            Ok(FinalizedBlob {
                object_key: resolved_key,
                local_path: None,
                sha256,
                size_bytes,
            })
        }
        ArtifactBackend::LocalFs => {
            if session.written_bytes != session.max_bytes {
                return Err(LabError::conflict(
                    format!(
                        "Upload is incomplete: received {} of {} bytes",
                        session.written_bytes, session.max_bytes
                    ),
                    Some("Upload the remaining chunks before calling /complete."),
                ));
            }
            let Some(staging_str) = session.staging_path.as_deref() else {
                return Err(LabError::backend(
                    "LocalFS upload session is missing staging_path",
                    None,
                ));
            };
            let staging_path = PathBuf::from(staging_str);
            let (actual_size, actual_sha, head_bytes) = hash_and_peek_file(&staging_path).await?;
            if actual_size != session.max_bytes {
                return Err(LabError::invalid(
                    format!(
                        "Uploaded file size mismatch: expected {} bytes, got {actual_size}",
                        session.max_bytes
                    ),
                    None,
                ));
            }
            if actual_sha != sha256 {
                return Err(LabError::invalid(
                    format!(
                        "Uploaded file SHA-256 mismatch (claimed {sha256}, actual {actual_sha})"
                    ),
                    Some("Retry uploading the file."),
                ));
            }
            if let Some((magic, file_name)) = magic_check {
                pack_artifacts::check_magic(magic, file_name, &head_bytes)?;
            }
            let promoted = st
                .artifacts
                .promote_staging(&staging_path, &final_object_key, read_only)
                .await?;
            st.storage.release_reservation(session.id);
            let deleted = db::delete_upload_session(&st.db, session.id).await?;
            if deleted.is_none() {
                return Err(LabError::conflict(
                    "Upload session was already completed or removed",
                    None,
                ));
            }
            Ok(FinalizedBlob {
                object_key: final_object_key,
                local_path: Some(promoted),
                sha256,
                size_bytes: actual_size,
            })
        }
    };
    if result.is_ok() {
        st.uploads.remove_session_lock(session.id);
    }
    result
}

async fn hash_and_peek_file(path: &Path) -> LabResult<(u64, String, Vec<u8>)> {
    let p = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> LabResult<(u64, String, Vec<u8>)> {
        use std::io::Read as _;
        let mut f = std::fs::File::open(&p)
            .map_err(|e| LabError::backend(format!("Couldn't open {}: {e}", p.display()), None))?;
        let mut hasher = Sha256::new();
        let mut head = Vec::with_capacity(128);
        let mut total = 0u64;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|e| {
                LabError::backend(format!("Couldn't read {}: {e}", p.display()), None)
            })?;
            if n == 0 {
                break;
            }
            if head.len() < 128 {
                let take = (128 - head.len()).min(n);
                head.extend_from_slice(&buf[..take]);
            }
            hasher.update(&buf[..n]);
            total = total.saturating_add(n as u64);
        }
        Ok((total, hex::encode(hasher.finalize()), head))
    })
    .await
    .map_err(|e| LabError::backend(format!("SHA-256 verification task panicked: {e}"), None))?
}
