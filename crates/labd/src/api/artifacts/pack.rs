//! Admin human-only software pack artifact resumable upload routes (`/api/packs/uploads/*`)
//! and ref-counted artifact store garbage collection.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use lab_core::{
    ApiError, ArtifactSource, CompleteUploadRequest, LabError, MAX_PACK_ARTIFACT_BYTES,
    PackArtifactInfo, SignPartsRequest, SignPartsResponse, StartUploadRequest, StartUploadResponse,
    UploadPurpose,
};
use uuid::Uuid;

use crate::artifacts::{PendingUploadMeta, normalize_sha256, pack_key};
use crate::auth::CurrentUser;
use crate::db::{self, UploadTargetKind};
use crate::error::{ApiJson, ApiPath, ApiQuery, AppError, AppResult};
use crate::packs::{artifacts as pack_artifacts, store as pack_store};
use crate::state::AppState;

use super::ChunkOffsetQuery;
use super::engine::{
    R2KeyPromotion, StartParams, UploadOwner, finalize_upload_blob, head_upload_response,
    load_owned_session, patch_chunk_common, sign_parts_common, start_upload_common,
};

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
    user.require_not_viewer()?;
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
    if !pack_store::can_manage_resource(pack.scope, pack.owner_id, &user) {
        return Err(LabError::forbidden(
            "You don't have permission to upload artifacts for this software pack",
            Some("Ask an admin, operator, or the pack owner."),
        )
        .into());
    }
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
        if !pack_store::can_manage_resource(profile.scope, profile.owner_id, &user) {
            return Err(LabError::forbidden(
                "You don't have permission to upload artifacts for this pack profile",
                Some("Ask an admin, operator, or the profile owner."),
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
    user.require_not_viewer()?;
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
        .and_then(|()| user.require_not_viewer())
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
#[utoipa::path(
    head,
    path = "/api/packs/uploads/{id}",
    tag = "packs",
    params(("id" = Uuid, Path, description = "Upload session ID")),
    responses((status = 200, description = "Committed byte offset returned in Upload-Offset header"), (status = 403, body = ApiError), (status = 404, body = ApiError))
)]
pub async fn head_pack_upload(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> Response {
    if let Err(e) = user
        .require_human_session()
        .and_then(|()| user.require_not_viewer())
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
    user.require_not_viewer()?;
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
    if !pack_store::can_manage_resource(pack.scope, pack.owner_id, &user) {
        return Err(LabError::forbidden(
            "You don't have permission to upload artifacts for this software pack",
            Some("Ask an admin, operator, or the pack owner."),
        )
        .into());
    }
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
        R2KeyPromotion::Required,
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
