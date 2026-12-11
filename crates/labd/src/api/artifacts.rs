//! Scoped worker artifact download routes (`/api/node/artifacts/*`) and unified 64 MiB resumable
//! multipart/chunked upload routes for worker nodes (`/api/node/artifacts/uploads/*`), admin ISOs
//! (`/api/images/uploads/*`), and software pack artifacts (`/api/packs/uploads/*`) (§6.1–6.4, §8.2,
//! §9.3, §9.7).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt as _;
use lab_core::{
    ApiError, ArtifactSource, CompleteUploadRequest, Image, ImageKind, ImageState, LabError,
    LabResult, MAX_PACK_ARTIFACT_BYTES, PackArtifactInfo, SignPartsRequest, SignPartsResponse,
    SignedPartUrl, StartUploadRequest, StartUploadResponse, UploadMode, UploadPurpose,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
use tower_http::services::ServeFile;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::api::nodes::{OptionalPeer, authenticate_node};
use crate::artifacts::{
    ArtifactDownload, CompletedUploadInfo, PRESIGNED_URL_TTL, PendingUploadMeta,
    UPLOAD_SESSION_TTL, archive_key, golden_key, is_valid_r2_image_key, iso_key, normalize_sha256,
    pack_key,
};
use crate::auth::{CurrentUser, extract_bearer};
use crate::config::ArtifactBackend;
use crate::db::{self, NewUploadSession, UploadSessionRecord, UploadTargetKind};
use crate::error::{ApiJson, ApiPath, ApiQuery, AppError, AppResult};
use crate::images::store as image_store;
use crate::packs::{artifacts as pack_artifacts, store as pack_store};
use crate::ratelimit::resolve_client_ip;
use crate::state::AppState;

/// Maximum `PATCH` chunk body size (64 MiB + small headroom; fixed uniform part size per §6.4).
pub const MAX_CHUNK_BODY_BYTES: usize = (lab_node::DEFAULT_ARTIFACT_CHUNK_BYTES as usize) + 1024;

/// Maximum number of presigned part URLs requested in a single `POST .../parts` call.
const MAX_SIGN_PARTS_BATCH: usize = 100;

/// Maximum ISO upload size (64 GiB safety ceiling).
const MAX_ISO_UPLOAD_BYTES: u64 = 64 << 30;

/// Cloudflare R2 / S3 single-request `CopyObject` upper bound (5 GiB).
const R2_COPY_OBJECT_LIMIT_BYTES: u64 = 5 << 30;

/// Query string for `PATCH .../uploads/{id}?offset=<bytes>`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ChunkOffsetQuery {
    /// Byte offset where this chunk starts (must match the session's current `written_bytes`).
    #[serde(default)]
    pub offset: u64,
}

fn json_error(status: StatusCode, code: &str, message: &str, hint: Option<&str>) -> Response {
    (
        status,
        axum::Json(ApiError {
            code: code.to_owned(),
            message: message.to_owned(),
            hint: hint.map(str::to_owned),
            field: None,
        }),
    )
        .into_response()
}

fn rate_limited(retry_after_secs: u64) -> Response {
    let mut resp = json_error(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
        "Too many failed node authentication attempts",
        Some(&format!("Try again in {retry_after_secs} seconds.")),
    );
    if let Ok(v) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// Authenticate a machine-to-machine worker node request on `/api/node/artifacts/*`:
/// rejects `Origin` (`403`), enforces `auth_failures` IP rate limiting (`429`), and verifies
/// `Authorization: Bearer labnode_...` in constant time against PostgreSQL `nodes`.
async fn require_node_auth(
    st: &AppState,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> Result<std::sync::Arc<crate::providers::NodeHandle>, Response> {
    if headers.contains_key(header::ORIGIN) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Browser Origin headers are not allowed on /api/node/artifacts/*",
            Some("Connect using lab-node without an Origin header."),
        ));
    }

    let ip_key = resolve_client_ip(
        peer,
        headers,
        &st.trusted_proxies,
        st.config.auth.cloudflare_access.is_some(),
    );
    if let Some(retry) = st.ratelimit.auth_failures.is_limited(&ip_key) {
        return Err(rate_limited(retry));
    }

    let authed = match extract_bearer(headers) {
        Some(tok) => authenticate_node(st, tok).await,
        None => None,
    };
    let Some(handle) = authed else {
        let _ = st.ratelimit.auth_failures.check(&ip_key);
        return Err(json_error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Invalid or missing node bearer token",
            Some("Authenticate with a valid labnode_... token."),
        ));
    };
    Ok(handle)
}

async fn serve_download_action(action: ArtifactDownload, req: Request) -> Response {
    match action {
        ArtifactDownload::PresignedRedirect { url, .. } => {
            let Ok(loc) = HeaderValue::from_str(&url) else {
                return AppError::from(LabError::backend(
                    "Presigned URL was not valid ASCII",
                    None,
                ))
                .into_response();
            };
            (
                StatusCode::FOUND,
                [
                    (header::LOCATION, loc),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
            )
                .into_response()
        }
        ArtifactDownload::LocalFile(path) => match ServeFile::new(&path).try_call(req).await {
            Ok(resp) => resp.into_response(),
            Err(e) => AppError::from(LabError::backend(
                format!("Couldn't serve artifact {}: {e}", path.display()),
                None,
            ))
            .into_response(),
        },
    }
}

// ===========================================================================
// Scoped Worker Artifact Downloads (`/api/node/artifacts/*`)
// ===========================================================================

/// Worker node download for content-addressed golden images, ISOs, or an active archive restore
/// explicitly assigned to the authenticated `node_id` (§6.2, §8.2).
///
/// Returns `302 Found` to a 15-minute presigned R2 `GET` URL in R2 mode, or streams `200`/`206`
/// RFC 9110 `Range`/`If-Range`/`HEAD` responses via `tower-http/fs` `ServeFile` in `LocalFS` mode.
pub async fn node_download_artifact(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    ApiPath(raw_sha256): ApiPath<String>,
    req: Request,
) -> Response {
    let node = match require_node_auth(&st, peer, req.headers()).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let sha256 = match normalize_sha256(&raw_sha256) {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };

    // 1. Authorized `ready` golden or ISO image in `images`.
    match image_store::find_ready_image_by_sha256(&st.db, &sha256).await {
        Ok(Some(rec)) => {
            let action = if st.artifacts.backend() == ArtifactBackend::R2 {
                let key = if is_valid_r2_image_key(&rec.image.path) {
                    rec.image.path.clone()
                } else {
                    let key_res = match rec.image.kind {
                        ImageKind::Golden => golden_key(&sha256),
                        ImageKind::Iso => iso_key(&sha256),
                    };
                    match key_res {
                        Ok(k) => k,
                        Err(e) => return AppError::from(e).into_response(),
                    }
                };
                st.artifacts.download_action(&key).await
            } else {
                let key_res = match rec.image.kind {
                    ImageKind::Golden => golden_key(&sha256),
                    ImageKind::Iso => iso_key(&sha256),
                };
                let key = match key_res {
                    Ok(k) => k,
                    Err(e) => return AppError::from(e).into_response(),
                };
                // LocalFS: prefer the recorded image file path when present on disk (supporting
                // existing catalog/registered files as well as sha256-addressed uploads), always
                // enforcing Storage removable-mount guards.
                let recorded = PathBuf::from(&rec.image.path);
                if !rec.image.path.is_empty() && recorded.is_file() {
                    if let Err(e) = st.storage.require_readable(&recorded) {
                        return AppError::from(e).into_response();
                    }
                    Ok(ArtifactDownload::LocalFile(recorded))
                } else {
                    st.artifacts.download_action(&key).await
                }
            };
            return match action {
                Ok(a) => serve_download_action(a, req).await,
                Err(e) => AppError::from(e).into_response(),
            };
        }
        Ok(None) => {}
        Err(e) => return AppError::from(e).into_response(),
    }

    // 2. Authorized active archive restore explicitly assigned to *this* authenticated `node_id`.
    let restoring = match db::list_restoring_archives_for_node(&st.db, &node.id).await {
        Ok(rows) => rows,
        Err(e) => return AppError::from(e).into_response(),
    };
    for (_machine_id, archive_path) in restoring {
        let dir = Path::new(&archive_path);
        let Ok(manifest) = crate::services::archive::read_manifest(dir).await else {
            continue;
        };
        let Some(ref art_sha) = manifest.archive_sha256 else {
            continue;
        };
        if !art_sha.eq_ignore_ascii_case(&sha256) {
            continue;
        }
        let Some(ref art_key) = manifest.archive_object_key else {
            continue;
        };
        return match st.artifacts.download_action(art_key).await {
            Ok(action) => serve_download_action(action, req).await,
            Err(e) => AppError::from(e).into_response(),
        };
    }

    json_error(
        StatusCode::NOT_FOUND,
        "not_found",
        "Artifact not found or not authorized for this node",
        None,
    )
}

/// Worker node download for content-addressed software pack artifacts (`GET /api/node/artifacts/pack/{sha256}`, §9.3).
pub async fn node_download_pack_artifact(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    ApiPath(raw_sha256): ApiPath<String>,
    req: Request,
) -> Response {
    let _node = match require_node_auth(&st, peer, req.headers()).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let sha256 = match normalize_sha256(&raw_sha256) {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };

    match pack_store::count_artifact_sha256_refs(&st.db, &sha256).await {
        Ok(0) => {
            return json_error(
                StatusCode::NOT_FOUND,
                "not_found",
                "Pack artifact not found",
                None,
            );
        }
        Ok(_) => {}
        Err(e) => return AppError::from(e).into_response(),
    }

    let key = match pack_key(&sha256) {
        Ok(k) => k,
        Err(e) => return AppError::from(e).into_response(),
    };
    match st.artifacts.download_action(&key).await {
        Ok(action) => serve_download_action(action, req).await,
        Err(e) => AppError::from(e).into_response(),
    }
}

// ===========================================================================
// Shared Resumable 64 MiB Upload Engine
// ===========================================================================

enum UploadOwner {
    Node(String),
    User(Uuid),
}

struct StartParams {
    owner: UploadOwner,
    job_id: Option<Uuid>,
    purpose: UploadPurpose,
    target_kind: UploadTargetKind,
    object_key: String,
    expected_sha256: Option<String>,
    size_bytes: u64,
    admin_error_wording: bool,
    pending_meta: PendingUploadMeta,
}

async fn start_upload_common(st: &AppState, params: StartParams) -> LabResult<StartUploadResponse> {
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

async fn load_owned_session(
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

async fn sign_parts_common(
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

async fn patch_chunk_common(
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
    let Some(staging_path) = session.staging_path.as_deref() else {
        return Err(AppError::from(LabError::backend(
            "LocalFS upload session is missing staging_path",
            None,
        ))
        .into_response());
    };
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
        .update_reservation_remaining(session.id, session.max_bytes.saturating_sub(new_offset));
    Ok(new_offset)
}

fn head_upload_response(session: &UploadSessionRecord) -> Response {
    let mut resp = StatusCode::OK.into_response();
    if let Ok(v) = HeaderValue::from_str(&session.written_bytes.to_string()) {
        resp.headers_mut().insert("upload-offset", v);
    }
    if let Ok(v) = HeaderValue::from_str(&session.max_bytes.to_string()) {
        resp.headers_mut().insert("x-upload-max-bytes", v);
    }
    resp
}

struct FinalizedBlob {
    object_key: String,
    local_path: Option<PathBuf>,
    sha256: String,
    size_bytes: u64,
}

async fn finalize_upload_blob(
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

    match session.storage_backend {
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
            let _ = db::delete_upload_session(&st.db, session.id).await;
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
            let _ = db::delete_upload_session(&st.db, session.id).await;
            Ok(FinalizedBlob {
                object_key: final_object_key,
                local_path: Some(promoted),
                sha256,
                size_bytes: actual_size,
            })
        }
    }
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

// ===========================================================================
// Worker Node Upload Endpoints (`/api/node/artifacts/uploads/*`)
// ===========================================================================

/// Worker node: start a 64 MiB resumable upload session backed by a controller-issued `UploadGrant`.
pub async fn node_start_upload(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    ApiJson(req): ApiJson<StartUploadRequest>,
) -> Response {
    let node = match require_node_auth(&st, peer, &headers).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let Some(grant_id) = req.grant_id else {
        return AppError::from(LabError::invalid(
            "grant_id is required for worker artifact uploads",
            None,
        ))
        .into_response();
    };
    let grant =
        match st
            .uploads
            .validate_node_grant(grant_id, &node.id, req.purpose, req.size_bytes)
        {
            Ok(g) => g,
            Err(e) => return AppError::from(e).into_response(),
        };

    let expected_sha256 = match req.sha256.as_deref() {
        Some(raw) => match normalize_sha256(raw) {
            Ok(s) => Some(s),
            Err(e) => return AppError::from(e).into_response(),
        },
        None => None,
    };

    let object_key_res = match req.purpose {
        UploadPurpose::Golden => match expected_sha256.as_deref() {
            Some(sha) => golden_key(sha),
            None => Err(LabError::invalid(
                "sha256 is required when starting a golden image upload",
                None,
            )),
        },
        UploadPurpose::Archive => match grant.object_key_override.clone() {
            Some(k) => Ok(k),
            None => archive_key(&grant_id.to_string()),
        },
        UploadPurpose::Iso => match expected_sha256.as_deref() {
            Some(sha) => iso_key(sha),
            None => Err(LabError::invalid(
                "sha256 is required when starting an ISO upload",
                None,
            )),
        },
        UploadPurpose::PackArtifact => match expected_sha256.as_deref() {
            Some(sha) => pack_key(sha),
            None => Err(LabError::invalid(
                "sha256 is required when starting a pack artifact upload",
                None,
            )),
        },
    };
    let object_key = match object_key_res {
        Ok(k) => k,
        Err(e) => return AppError::from(e).into_response(),
    };

    match start_upload_common(
        &st,
        StartParams {
            owner: UploadOwner::Node(node.id.clone()),
            job_id: grant.job_id,
            purpose: req.purpose,
            target_kind: grant.target_kind,
            object_key,
            expected_sha256,
            size_bytes: req.size_bytes,
            admin_error_wording: true,
            pending_meta: PendingUploadMeta {
                grant_id: Some(grant_id),
                file_name: req.file_name,
                ..PendingUploadMeta::default()
            },
        },
    )
    .await
    {
        Ok(resp) => (StatusCode::CREATED, ApiJson(resp)).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Worker node: request short-lived (15-min) presigned R2 `UploadPart` URLs.
pub async fn node_sign_upload_parts(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<SignPartsRequest>,
) -> Response {
    let node = match require_node_auth(&st, peer, &headers).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&st, id, &UploadOwner::Node(node.id.clone()), None).await
    {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };
    match sign_parts_common(&st, &session, &req).await {
        Ok(resp) => ApiJson(resp).into_response(),
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Worker node: upload one ≤ 64 MiB chunk in `LocalFS` fallback mode (`PATCH ?offset=`).
pub async fn node_patch_upload_chunk(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<ChunkOffsetQuery>,
    body: Body,
) -> Response {
    let node = match require_node_auth(&st, peer, &headers).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&st, id, &UploadOwner::Node(node.id.clone()), None).await
    {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };
    match patch_chunk_common(&st, &session, q.offset, &headers, body).await {
        Ok(new_offset) => {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            if let Ok(v) = HeaderValue::from_str(&new_offset.to_string()) {
                resp.headers_mut().insert("upload-offset", v);
            }
            resp
        }
        Err(resp) => resp,
    }
}

/// Worker node: query committed `Upload-Offset` for resuming a `LocalFS` chunked upload.
pub async fn node_head_upload(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    ApiPath(id): ApiPath<Uuid>,
) -> Response {
    let node = match require_node_auth(&st, peer, &headers).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&st, id, &UploadOwner::Node(node.id.clone()), None).await
    {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };
    head_upload_response(&session)
}

/// Worker node: finalize a multipart or chunked upload, verify SHA-256 / `HeadObject.size`, and
/// record the promoted artifact for the awaiting controller job.
pub async fn node_complete_upload(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<CompleteUploadRequest>,
) -> Response {
    let node = match require_node_auth(&st, peer, &headers).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&st, id, &UploadOwner::Node(node.id.clone()), None).await
    {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };
    let read_only = session.purpose == UploadPurpose::Golden;
    let finalized = match finalize_upload_blob(
        &st,
        &session,
        &req,
        session.object_key.clone(),
        read_only,
        None,
    )
    .await
    {
        Ok(f) => f,
        Err(e) => return AppError::from(e).into_response(),
    };
    let meta = st.uploads.take_pending_meta(id);
    if let Some(grant_id) = meta.as_ref().and_then(|m| m.grant_id) {
        st.uploads.revoke_grant(grant_id);
    }
    st.uploads.record_completed(CompletedUploadInfo {
        upload_id: id,
        grant_id: meta.and_then(|m| m.grant_id),
        purpose: session.purpose,
        object_key: finalized.object_key.clone(),
        local_path: finalized.local_path.clone(),
        sha256: finalized.sha256.clone(),
        size_bytes: finalized.size_bytes,
    });
    (
        StatusCode::OK,
        axum::Json(serde_json::json!({
            "upload_id": id,
            "object_key": finalized.object_key,
            "sha256": finalized.sha256,
            "size_bytes": finalized.size_bytes,
        })),
    )
        .into_response()
}

// ===========================================================================
// Admin / `labctl` ISO Resumable Upload Endpoints (`/api/images/uploads/*`)
// ===========================================================================

/// Admins: start a resumable 64 MiB ISO upload session (R2 presigned multipart or `LocalFS` chunked).
#[utoipa::path(
    post,
    path = "/api/images/uploads",
    tag = "images",
    request_body = StartUploadRequest,
    responses(
        (status = 201, body = StartUploadResponse),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 409, body = ApiError),
    )
)]
pub async fn start_iso_upload(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<StartUploadRequest>,
) -> AppResult<(StatusCode, ApiJson<StartUploadResponse>)> {
    user.require_admin()?;
    if req.purpose != UploadPurpose::Iso {
        return Err(
            LabError::invalid("purpose must be \"iso\" for /api/images/uploads", None).into(),
        );
    }
    if req.size_bytes == 0 || req.size_bytes > MAX_ISO_UPLOAD_BYTES {
        return Err(LabError::invalid(
            format!("ISO upload size must be between 1 and {MAX_ISO_UPLOAD_BYTES} bytes"),
            None,
        )
        .into());
    }
    let catalog_id = req
        .catalog_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            LabError::invalid(
                "catalog_id is required when uploading an installer ISO",
                Some("Pass the catalog entry id, e.g. \"win11-24h2\" or \"virtio-win\"."),
            )
        })?
        .to_owned();

    let lib = st.images.library().ok_or_else(|| {
        LabError::unsupported("managing images (this labd runs without an image library)")
    })?;
    let entry = lib.catalog_def().require(&catalog_id)?;
    if matches!(entry, crate::catalog::Entry::Os(o) if o.download_is_golden()) {
        return Err(LabError::invalid(
            format!(
                "{} is a cloud golden image and cannot be uploaded as an ISO",
                entry.name()
            ),
            Some("Use `labctl image download` instead."),
        )
        .into());
    }
    if image_store::find_image(&st.db, &catalog_id, ImageKind::Iso, ImageState::Ready)
        .await?
        .is_some()
    {
        return Err(LabError::conflict(
            format!("{} already has a ready installer ISO", entry.name()),
            Some("Delete the old ISO first if you want to replace it."),
        )
        .into());
    }

    let expected_sha256 = req.sha256.as_deref().map(normalize_sha256).transpose()?;
    if let (Some(published), Some(claimed)) =
        (entry.source().sha256.as_deref(), expected_sha256.as_deref())
        && !published.eq_ignore_ascii_case(claimed)
    {
        return Err(crate::images::download::mismatch(entry.name(), published, claimed).into());
    }
    // When sha256 is omitted upfront (e.g. single-pass browser streaming), upload to a unique
    // `library/uploads/<uuid>.iso` key; `complete` promotes < 5 GiB ISOs to `library/sha256/<hex>.iso`
    // via server-side CopyObject and keeps `library/uploads/<uuid>.iso` recorded in `images.path`
    // for ISOs >= 5 GiB.
    let object_key = match expected_sha256.as_deref() {
        Some(sha) => iso_key(sha)?,
        None if st.artifacts.backend() == ArtifactBackend::R2 => {
            format!("library/uploads/{}.iso", Uuid::new_v4())
        }
        None => format!("library/pending/{}.iso", Uuid::new_v4()),
    };

    let resp = start_upload_common(
        &st,
        StartParams {
            owner: UploadOwner::User(user.0.id),
            job_id: None,
            purpose: UploadPurpose::Iso,
            target_kind: UploadTargetKind::Library,
            object_key,
            expected_sha256,
            size_bytes: req.size_bytes,
            admin_error_wording: true,
            pending_meta: PendingUploadMeta {
                catalog_id: Some(catalog_id),
                file_name: req.file_name,
                ..PendingUploadMeta::default()
            },
        },
    )
    .await?;
    Ok((StatusCode::CREATED, ApiJson(resp)))
}

/// Admins: presign 64 MiB R2 `UploadPart` URLs for an ISO upload session.
#[utoipa::path(
    post,
    path = "/api/images/uploads/{id}/parts",
    tag = "images",
    params(("id" = Uuid, Path, description = "Upload session ID")),
    request_body = SignPartsRequest,
    responses((status = 200, body = SignPartsResponse), (status = 400, body = ApiError), (status = 403, body = ApiError))
)]
pub async fn sign_iso_upload_parts(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<SignPartsRequest>,
) -> AppResult<ApiJson<SignPartsResponse>> {
    user.require_admin()?;
    let session = load_owned_session(
        &st,
        id,
        &UploadOwner::User(user.0.id),
        Some(UploadPurpose::Iso),
    )
    .await?;
    Ok(ApiJson(sign_parts_common(&st, &session, &req).await?))
}

/// Admins: upload one ≤ 64 MiB chunk of an ISO in `LocalFS` mode (`PATCH ?offset=`).
#[utoipa::path(
    patch,
    path = "/api/images/uploads/{id}",
    tag = "images",
    params(("id" = Uuid, Path, description = "Upload session ID"), ChunkOffsetQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses((status = 204), (status = 400, body = ApiError), (status = 409, body = ApiError))
)]
pub async fn patch_iso_upload_chunk(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<ChunkOffsetQuery>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(e) = user.require_admin() {
        return AppError::from(e).into_response();
    }
    let session = match load_owned_session(
        &st,
        id,
        &UploadOwner::User(user.0.id),
        Some(UploadPurpose::Iso),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };
    match patch_chunk_common(&st, &session, q.offset, &headers, body).await {
        Ok(new_offset) => {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            if let Ok(v) = HeaderValue::from_str(&new_offset.to_string()) {
                resp.headers_mut().insert("upload-offset", v);
            }
            resp
        }
        Err(resp) => resp,
    }
}

/// Admins: query committed `Upload-Offset` for an in-progress ISO upload.
pub async fn head_iso_upload(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> Response {
    if let Err(e) = user.require_admin() {
        return AppError::from(e).into_response();
    }
    let session = match load_owned_session(
        &st,
        id,
        &UploadOwner::User(user.0.id),
        Some(UploadPurpose::Iso),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };
    head_upload_response(&session)
}

/// Admins: finalize a resumable ISO upload and promote it into the image library as `ready`.
#[utoipa::path(
    post,
    path = "/api/images/uploads/{id}/complete",
    tag = "images",
    params(("id" = Uuid, Path, description = "Upload session ID")),
    request_body = CompleteUploadRequest,
    responses((status = 200, body = Image), (status = 400, body = ApiError), (status = 403, body = ApiError))
)]
pub async fn complete_iso_upload(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<CompleteUploadRequest>,
) -> AppResult<ApiJson<Image>> {
    user.require_admin()?;
    let session = load_owned_session(
        &st,
        id,
        &UploadOwner::User(user.0.id),
        Some(UploadPurpose::Iso),
    )
    .await?;
    let meta = st
        .uploads
        .get_pending_meta(id)
        .ok_or_else(|| LabError::conflict("Upload session metadata is missing", None))?;
    let catalog_id = meta
        .catalog_id
        .as_deref()
        .ok_or_else(|| LabError::invalid("Upload session is missing catalog_id", None))?;
    let lib = st.images.library().ok_or_else(|| {
        LabError::unsupported("managing images (this labd runs without an image library)")
    })?;
    let entry = lib.catalog_def().require(catalog_id)?;
    let sha256 = normalize_sha256(&req.sha256)?;
    if let Some(published) = entry.source().sha256.as_deref()
        && !published.eq_ignore_ascii_case(&sha256)
    {
        return Err(crate::images::download::mismatch(entry.name(), published, &sha256).into());
    }

    let final_key = iso_key(&sha256)?;
    let finalized = finalize_upload_blob(&st, &session, &req, final_key, false, None).await?;
    st.uploads.take_pending_meta(id);

    let stored_path = finalized.local_path.as_ref().map_or_else(
        || finalized.object_key.clone(),
        |p| p.to_string_lossy().into_owned(),
    );
    let image_id = Uuid::new_v4();
    let rec = image_store::ImageRecord {
        image: Image {
            id: image_id,
            catalog_id: catalog_id.to_owned(),
            kind: ImageKind::Iso,
            name: entry.name().to_owned(),
            path: stored_path.clone(),
            state: ImageState::Ready,
            size_bytes: Some(finalized.size_bytes),
            sha256: Some(finalized.sha256.clone()),
            managed: true,
            used_by: 0,
            used_by_names: vec![],
            job_id: None,
            error: None,
            created_at: db::now(),
            custom: None,
            baked_packs: Vec::new(),
        },
        source_url: None,
        built_from: None,
    };
    image_store::insert_image(&st.db, &rec).await?;

    db::audit(
        &st.db,
        Some(&user.0),
        "image.register",
        "image",
        Some(catalog_id.to_owned()),
        serde_json::json!({
            "image_id": image_id,
            "path": stored_path,
            "sha256": finalized.sha256,
            "size_bytes": finalized.size_bytes,
            "upload_id": id,
        }),
    )
    .await?;

    Ok(ApiJson(rec.image))
}

// ===========================================================================
// Admin Human-Only Software Pack Artifact Resumable Uploads (`/api/packs/uploads/*`, §9.3, §9.7)
// ===========================================================================

/// Admin human-only: start a resumable 64 MiB software pack artifact upload (up to 2 GiB, optional
/// `profile_id` for profile overrides; hard-blocked `403` for Bearer API tokens per §9.7).
#[utoipa::path(
    post,
    path = "/api/packs/uploads",
    tag = "packs",
    request_body = StartUploadRequest,
    responses(
        (status = 201, body = StartUploadResponse),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
    )
)]
pub async fn start_pack_upload(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<StartUploadRequest>,
) -> AppResult<(StatusCode, ApiJson<StartUploadResponse>)> {
    user.require_human_session()?;
    user.require_admin()?;
    if req.purpose != UploadPurpose::PackArtifact {
        return Err(LabError::invalid(
            "purpose must be \"pack_artifact\" for /api/packs/uploads",
            None,
        )
        .into());
    }
    let pack_id = req.pack_id.ok_or_else(|| {
        LabError::invalid(
            "pack_id is required for software pack artifact uploads",
            None,
        )
    })?;
    let os = req.os.ok_or_else(|| {
        LabError::invalid("os is required for software pack artifact uploads", None)
    })?;
    let file_name =
        crate::packs::validate_file_name(req.file_name.as_deref().ok_or_else(|| {
            LabError::invalid("file_name is required for pack artifact uploads", None)
        })?)?;

    let pack = pack_store::get_pack(&st.db, pack_id)
        .await?
        .ok_or_else(|| LabError::not_found("Software pack"))?;
    if let Some(pid) = req.profile_id {
        let profile = pack_store::get_profile(&st.db, pid)
            .await?
            .ok_or_else(|| LabError::not_found("Pack profile"))?;
        if profile.pack_id != pack_id {
            return Err(LabError::invalid(
                "Pack profile does not belong to the specified pack_id",
                None,
            )
            .into());
        }
    }
    let os_spec = pack.manifest.os.get(os).ok_or_else(|| {
        LabError::invalid(
            format!("Pack '{}' is not configured for {os:?}", pack.slug),
            None,
        )
    })?;
    let art_spec = os_spec.artifact.clone().unwrap_or_default();
    let max_allowed = art_spec.max_bytes.min(MAX_PACK_ARTIFACT_BYTES);
    if req.size_bytes == 0 || req.size_bytes > max_allowed {
        return Err(LabError::invalid(
            format!(
                "Pack artifact size ({} bytes) must be between 1 and {max_allowed} bytes",
                req.size_bytes
            ),
            Some("Maximum pack artifact size is 2 GiB."),
        )
        .into());
    }

    let expected_sha256 = req.sha256.as_deref().map(normalize_sha256).transpose()?;
    if let (Some(pin), Some(claimed)) = (art_spec.sha256_pin.as_deref(), expected_sha256.as_deref())
        && !pin.trim().eq_ignore_ascii_case(claimed)
    {
        return Err(LabError::invalid(
            format!("Artifact SHA-256 does not match pack sha256_pin ({pin})"),
            None,
        )
        .into());
    }

    // Packs are capped at 2 GiB (well below R2's 5 GiB CopyObject limit), so when sha256 is
    // omitted upfront (e.g. single-pass browser streaming), upload to `packs/pending/<uuid>` and
    // server-side copy to canonical `packs/sha256/<hex>` on `complete`.
    let object_key = match expected_sha256.as_deref() {
        Some(sha) => pack_key(sha)?,
        None => format!("packs/pending/{}", Uuid::new_v4()),
    };

    let resp = start_upload_common(
        &st,
        StartParams {
            owner: UploadOwner::User(user.0.id),
            job_id: None,
            purpose: UploadPurpose::PackArtifact,
            target_kind: UploadTargetKind::Packs,
            object_key,
            expected_sha256,
            size_bytes: req.size_bytes,
            admin_error_wording: true,
            pending_meta: PendingUploadMeta {
                pack_id: Some(pack_id),
                profile_id: req.profile_id,
                os: Some(os),
                file_name: Some(file_name),
                ..PendingUploadMeta::default()
            },
        },
    )
    .await?;
    Ok((StatusCode::CREATED, ApiJson(resp)))
}

/// Admin human-only: presign 64 MiB R2 `UploadPart` URLs for a pack artifact upload.
#[utoipa::path(
    post,
    path = "/api/packs/uploads/{id}/parts",
    tag = "packs",
    params(("id" = Uuid, Path, description = "Upload session ID")),
    request_body = SignPartsRequest,
    responses((status = 200, body = SignPartsResponse), (status = 400, body = ApiError), (status = 403, body = ApiError))
)]
pub async fn sign_pack_upload_parts(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<SignPartsRequest>,
) -> AppResult<ApiJson<SignPartsResponse>> {
    user.require_human_session()?;
    user.require_admin()?;
    let session = load_owned_session(
        &st,
        id,
        &UploadOwner::User(user.0.id),
        Some(UploadPurpose::PackArtifact),
    )
    .await?;
    Ok(ApiJson(sign_parts_common(&st, &session, &req).await?))
}

/// Admin human-only: upload one ≤ 64 MiB chunk of a software pack artifact in `LocalFS` mode.
#[utoipa::path(
    patch,
    path = "/api/packs/uploads/{id}",
    tag = "packs",
    params(("id" = Uuid, Path, description = "Upload session ID"), ChunkOffsetQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses((status = 204), (status = 400, body = ApiError), (status = 403, body = ApiError), (status = 409, body = ApiError))
)]
pub async fn patch_pack_upload_chunk(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<ChunkOffsetQuery>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(e) = user
        .require_human_session()
        .and_then(|()| user.require_admin())
    {
        return AppError::from(e).into_response();
    }
    let session = match load_owned_session(
        &st,
        id,
        &UploadOwner::User(user.0.id),
        Some(UploadPurpose::PackArtifact),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };
    match patch_chunk_common(&st, &session, q.offset, &headers, body).await {
        Ok(new_offset) => {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            if let Ok(v) = HeaderValue::from_str(&new_offset.to_string()) {
                resp.headers_mut().insert("upload-offset", v);
            }
            resp
        }
        Err(resp) => resp,
    }
}

/// Admin human-only: query committed `Upload-Offset` for an in-progress pack artifact upload.
pub async fn head_pack_upload(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> Response {
    if let Err(e) = user
        .require_human_session()
        .and_then(|()| user.require_admin())
    {
        return AppError::from(e).into_response();
    }
    let session = match load_owned_session(
        &st,
        id,
        &UploadOwner::User(user.0.id),
        Some(UploadPurpose::PackArtifact),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => return AppError::from(e).into_response(),
    };
    head_upload_response(&session)
}

/// Admin human-only: finalize a resumable pack artifact upload, promote into `ArtifactStore`,
/// upsert `pack_artifacts` (with optional `profile_id`), and run ref-counted GC on any replaced blob.
#[utoipa::path(
    post,
    path = "/api/packs/uploads/{id}/complete",
    tag = "packs",
    params(("id" = Uuid, Path, description = "Upload session ID")),
    request_body = CompleteUploadRequest,
    responses((status = 200, body = PackArtifactInfo), (status = 400, body = ApiError), (status = 403, body = ApiError))
)]
pub async fn complete_pack_upload(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<CompleteUploadRequest>,
) -> AppResult<ApiJson<PackArtifactInfo>> {
    user.require_human_session()?;
    user.require_admin()?;
    let session = load_owned_session(
        &st,
        id,
        &UploadOwner::User(user.0.id),
        Some(UploadPurpose::PackArtifact),
    )
    .await?;
    let meta = st
        .uploads
        .get_pending_meta(id)
        .ok_or_else(|| LabError::conflict("Upload session metadata is missing", None))?;
    let pack_id = meta
        .pack_id
        .ok_or_else(|| LabError::invalid("Upload session is missing pack_id", None))?;
    let os = meta
        .os
        .ok_or_else(|| LabError::invalid("Upload session is missing os", None))?;
    let file_name = meta
        .file_name
        .as_deref()
        .ok_or_else(|| LabError::invalid("Upload session is missing file_name", None))?
        .to_owned();

    let pack = pack_store::get_pack(&st.db, pack_id)
        .await?
        .ok_or_else(|| LabError::not_found("Software pack"))?;
    let os_spec = pack.manifest.os.get(os).ok_or_else(|| {
        LabError::invalid(
            format!("Pack '{}' is not configured for {os:?}", pack.slug),
            None,
        )
    })?;
    let art_spec = os_spec.artifact.clone().unwrap_or_default();

    let sha256 = normalize_sha256(&req.sha256)?;
    if let Some(pin) = art_spec.sha256_pin.as_deref()
        && !pin.trim().eq_ignore_ascii_case(&sha256)
    {
        return Err(LabError::invalid(
            format!(
                "Artifact SHA-256 mismatch: expected {}, got {sha256}",
                pin.trim()
            ),
            Some("Update sha256_pin or upload the matching installer artifact."),
        )
        .into());
    }

    let final_key = pack_key(&sha256)?;
    let finalized = finalize_upload_blob(
        &st,
        &session,
        &req,
        final_key,
        false,
        Some((art_spec.magic_check, &file_name)),
    )
    .await?;
    st.uploads.take_pending_meta(id);

    let (info, old_sha) = pack_store::upsert_pack_artifact(
        &st.db,
        pack_store::UpsertArtifact {
            pack_id,
            profile_id: meta.profile_id,
            os,
            source: ArtifactSource::Upload,
            file_name: file_name.clone(),
            sha256: finalized.sha256.clone(),
            size_bytes: finalized.size_bytes,
            download_url: None,
        },
    )
    .await?;

    // Ref-counted GC across both R2 and LocalFS when replacing an unreferenced blob (§9.3).
    if let Some(prev) = old_sha
        && prev != finalized.sha256
    {
        gc_pack_artifact_in_store(&st, &prev).await;
    }

    if let Some(pid) = meta.profile_id {
        let profile_name = pack_store::get_profile(&st.db, pid)
            .await?
            .map_or_else(|| pid.to_string(), |p| p.name);
        db::audit(
            &st.db,
            Some(&user.0),
            "pack_profile.artifact_upload",
            "pack_profile",
            Some(pid.to_string()),
            serde_json::json!({
                "name": profile_name,
                "pack_slug": pack.slug,
                "os": os,
                "file_name": file_name,
                "sha256": finalized.sha256,
                "size_bytes": finalized.size_bytes,
            }),
        )
        .await?;
    } else {
        db::audit(
            &st.db,
            Some(&user.0),
            "pack.artifact_upload",
            "pack",
            Some(pack_id.to_string()),
            serde_json::json!({
                "pack_slug": pack.slug,
                "name": pack.name,
                "os": os,
                "file_name": file_name,
                "sha256": finalized.sha256,
                "size_bytes": finalized.size_bytes,
            }),
        )
        .await?;
    }

    Ok(ApiJson(info))
}

/// Delete a content-addressed pack artifact blob from [`crate::artifacts::ArtifactStore`] (both
/// R2 and `LocalFS`) only when zero `pack_artifacts` rows still reference `sha256` (§9.3).
pub async fn gc_pack_artifact_in_store(st: &AppState, sha256: &str) {
    let Ok(hex) = normalize_sha256(sha256) else {
        return;
    };
    match pack_store::count_artifact_sha256_refs(&st.db, &hex).await {
        Ok(0) => {
            if let Ok(key) = pack_key(&hex)
                && let Err(e) = st.artifacts.delete(&key).await
            {
                tracing::warn!(sha256 = %hex, key = %key, error = %e, "failed to GC pack artifact from ArtifactStore");
            }
            pack_artifacts::gc_artifact_blob(&st.db, &st.config.data_dir, &hex).await;
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(sha256 = %hex, error = %e, "failed to count pack artifact refs for GC");
        }
    }
}
