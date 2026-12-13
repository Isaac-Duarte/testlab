//! Worker node resumable upload routes (`/api/node/artifacts/uploads/*`).

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use lab_core::{
    CompleteUploadRequest, LabError, SignPartsRequest, StartUploadRequest, UploadPurpose,
};
use uuid::Uuid;

use crate::api::nodes::OptionalPeer;
use crate::artifacts::{
    CompletedUploadInfo, PendingUploadMeta, archive_key, golden_key, iso_key, normalize_sha256,
    pack_key,
};
use crate::error::{ApiJson, ApiPath, ApiQuery, AppError};
use crate::state::AppState;

use super::engine::{
    R2KeyPromotion, StartParams, UploadOwner, finalize_upload_blob, head_upload_response,
    load_owned_session, patch_chunk_common, sign_parts_common, start_upload_common,
};
use super::{ChunkOffsetQuery, require_node_auth};

/// RAII rollback guard that clears a grant's `consumed` flag if upload-session startup fails
/// before succeeding (keeping concurrent duplicate claims blocked while allowing worker retries
/// after transient errors).
struct GrantConsumeGuard<'a> {
    uploads: &'a crate::artifacts::UploadManager,
    grant_id: Option<Uuid>,
}

impl GrantConsumeGuard<'_> {
    fn commit(&mut self) {
        self.grant_id = None;
    }
}

impl Drop for GrantConsumeGuard<'_> {
    fn drop(&mut self) {
        if let Some(gid) = self.grant_id.take() {
            self.uploads.release_node_grant(gid);
        }
    }
}

/// Worker node: start a 64 MiB resumable upload session backed by a controller-issued `UploadGrant`.
#[utoipa::path(
    post,
    path = "/api/node/artifacts/uploads",
    tag = "host",
    request_body = StartUploadRequest,
    responses(
        (status = 201, body = lab_core::StartUploadResponse),
        (status = 400, body = lab_core::ApiError),
        (status = 401, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError),
    )
)]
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
    let mut grant_guard = GrantConsumeGuard {
        uploads: &st.uploads,
        grant_id: Some(grant_id),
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
        Ok(resp) => {
            grant_guard.commit();
            (StatusCode::CREATED, ApiJson(resp)).into_response()
        }
        Err(e) => AppError::from(e).into_response(),
    }
}

/// Worker node: request short-lived (15-min) presigned R2 `UploadPart` URLs.
#[utoipa::path(
    post,
    path = "/api/node/artifacts/uploads/{id}/parts",
    tag = "host",
    params(("id" = Uuid, Path, description = "Upload session ID")),
    request_body = SignPartsRequest,
    responses(
        (status = 200, body = lab_core::SignPartsResponse),
        (status = 400, body = lab_core::ApiError),
        (status = 401, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError),
    )
)]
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
#[utoipa::path(
    patch,
    path = "/api/node/artifacts/uploads/{id}",
    tag = "host",
    params(("id" = Uuid, Path, description = "Upload session ID"), ChunkOffsetQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = 204, description = "Chunk accepted; new byte offset returned in Upload-Offset header"),
        (status = 400, body = lab_core::ApiError),
        (status = 401, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError),
    )
)]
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
#[utoipa::path(
    head,
    path = "/api/node/artifacts/uploads/{id}",
    tag = "host",
    params(("id" = Uuid, Path, description = "Upload session ID")),
    responses(
        (status = 200, description = "Committed byte offset returned in Upload-Offset header"),
        (status = 401, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError),
    )
)]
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
#[utoipa::path(
    post,
    path = "/api/node/artifacts/uploads/{id}/complete",
    tag = "host",
    params(("id" = Uuid, Path, description = "Upload session ID")),
    request_body = CompleteUploadRequest,
    responses(
        (status = 200, description = "Upload finalized and promoted"),
        (status = 400, body = lab_core::ApiError),
        (status = 401, body = lab_core::ApiError),
    )
)]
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
        R2KeyPromotion::BestEffort,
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
