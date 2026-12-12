//! Admin / `labctl` ISO resumable upload routes (`/api/images/uploads/*`).

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use lab_core::{
    ApiError, CompleteUploadRequest, Image, ImageKind, ImageState, LabError, SignPartsRequest,
    SignPartsResponse, StartUploadRequest, StartUploadResponse, UploadPurpose,
};
use uuid::Uuid;

use crate::artifacts::{PendingUploadMeta, iso_key, normalize_sha256};
use crate::auth::CurrentUser;
use crate::config::ArtifactBackend;
use crate::db::{self, UploadTargetKind};
use crate::error::{ApiJson, ApiPath, ApiQuery, AppError, AppResult};
use crate::images::store as image_store;
use crate::state::AppState;

use super::ChunkOffsetQuery;
use super::engine::{
    StartParams, UploadOwner, finalize_upload_blob, head_upload_response, load_owned_session,
    patch_chunk_common, sign_parts_common, start_upload_common,
};

/// Maximum ISO upload size (64 GiB safety ceiling).
const MAX_ISO_UPLOAD_BYTES: u64 = 64 << 30;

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
    user.require_human_session()?;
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
            Some("Download it from the Images page instead."),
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
    user.require_human_session()?;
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
#[utoipa::path(
    head,
    path = "/api/images/uploads/{id}",
    tag = "images",
    params(("id" = Uuid, Path, description = "Upload session ID")),
    responses((status = 200, description = "Committed byte offset returned in Upload-Offset header"), (status = 403, body = ApiError), (status = 404, body = ApiError))
)]
pub async fn head_iso_upload(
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
    user.require_human_session()?;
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
        user.audit_detail(serde_json::json!({
            "image_id": image_id,
            "path": stored_path,
            "sha256": finalized.sha256,
            "size_bytes": finalized.size_bytes,
            "upload_id": id,
        })),
    )
    .await?;

    Ok(ApiJson(rec.image))
}
