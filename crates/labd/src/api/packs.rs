//! Thin HTTP handlers for Software Packs, Pack Profiles, Artifacts, Guided Checklists, and
//! per-machine pack lifecycle operations (§9.8).

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use lab_core::{
    CreatePackProfileRequest, CreatePackRequest, DownloadPackArtifactRequest,
    GuidedPackCompleteRequest, GuidedStepTickRequest, ImportTomlRequest, InstallPackRequest, Job,
    LabError, LabResult, MachinePackDetail, PackArtifactInfo, PackImportQuery, PackProfile,
    PackSyncResponse, RevealPackSecretResponse, RunPackActionRequest, SoftwarePack,
    SoftwarePackSummary, UpdatePackProfileRequest, UpdatePackRequest, UploadPackArtifactQuery,
};
use serde::Deserialize;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult, OptionalApiJson, parse_body_no_echo};
use crate::services::packs as svc;
use crate::state::AppState;

/// Extract TOML manifest text plus optional scope/visibility sharing metadata from either raw TOML
/// (`text/plain`, `application/toml`, with query params) or JSON (`ImportTomlRequest`).
pub(crate) fn extract_toml_import(
    headers: &HeaderMap,
    body: &Bytes,
    query: &PackImportQuery,
) -> LabResult<(String, svc::ImportAccessOptions)> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ct.contains("application/json") {
        let parsed: ImportTomlRequest = parse_body_no_echo(body)?;
        let opts = svc::ImportAccessOptions {
            scope: parsed.scope.or(query.scope),
            visibility: parsed.visibility.or(query.visibility),
            allowed_roles: parsed.allowed_roles,
            allowed_group_ids: parsed.allowed_group_ids,
            shared_user_ids: parsed.shared_user_ids,
        };
        return Ok((parsed.toml, opts));
    }
    let text = std::str::from_utf8(body).map_err(|_| {
        LabError::invalid(
            "TOML manifest must be valid UTF-8",
            Some("Send a UTF-8 .pack.toml / .runbook.toml document."),
        )
    })?;
    if text.trim_start().starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<ImportTomlRequest>(text)
    {
        let opts = svc::ImportAccessOptions {
            scope: parsed.scope.or(query.scope),
            visibility: parsed.visibility.or(query.visibility),
            allowed_roles: parsed.allowed_roles,
            allowed_group_ids: parsed.allowed_group_ids,
            shared_user_ids: parsed.shared_user_ids,
        };
        return Ok((parsed.toml, opts));
    }
    let opts = svc::ImportAccessOptions {
        scope: query.scope,
        visibility: query.visibility,
        ..svc::ImportAccessOptions::default()
    };
    Ok((text.to_owned(), opts))
}

/// Optional query filter for `GET /api/pack-profiles`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListPackProfilesQuery {
    /// Filter profiles to a single software pack ID.
    #[serde(default)]
    pub pack_id: Option<Uuid>,
}

// ===========================================================================
// Packs
// ===========================================================================

/// List all software packs visible to the caller (sanitized summaries).
#[utoipa::path(get, path = "/api/packs", tag = "packs",
    responses((status = 200, body = Vec<SoftwarePackSummary>)))]
pub async fn list_packs(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<SoftwarePackSummary>>> {
    Ok(ApiJson(svc::list_packs(&st, &user).await?))
}

/// Inspect one software pack (script bodies stripped unless owner, admin, or global operator human session).
#[utoipa::path(get, path = "/api/packs/{id}", tag = "packs",
    params(("id" = Uuid, Path, description = "Software pack ID")),
    responses((status = 200, body = SoftwarePack), (status = 404, body = lab_core::ApiError)))]
pub async fn get_pack(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<SoftwarePack>> {
    Ok(ApiJson(svc::get_pack(&st, &user, id).await?))
}

/// Create a global (admin/operator) or personal user software pack (human session only).
#[utoipa::path(post, path = "/api/packs", tag = "packs",
    request_body = CreatePackRequest,
    responses((status = 201, body = SoftwarePack), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError), (status = 409, body = lab_core::ApiError)))]
pub async fn create_pack(
    State(st): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<SoftwarePack>)> {
    user.require_human_session()?;
    let req: CreatePackRequest = parse_body_no_echo(&body)?;
    let pack = svc::create_pack(&st, &user, &req).await?;
    Ok((StatusCode::CREATED, ApiJson(pack)))
}

/// Update a software pack (owner, admin, or global operator human session; `GitOps` manifests are read-only).
#[utoipa::path(patch, path = "/api/packs/{id}", tag = "packs",
    params(("id" = Uuid, Path, description = "Software pack ID")),
    request_body = UpdatePackRequest,
    responses((status = 200, body = SoftwarePack), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError), (status = 409, body = lab_core::ApiError)))]
pub async fn update_pack(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<SoftwarePack>> {
    user.require_human_session()?;
    let req: UpdatePackRequest = parse_body_no_echo(&body)?;
    Ok(ApiJson(svc::update_pack(&st, &user, id, &req).await?))
}

/// Delete a software pack (owner, admin, or global operator human session).
#[utoipa::path(delete, path = "/api/packs/{id}", tag = "packs",
    params(("id" = Uuid, Path, description = "Software pack ID")),
    responses((status = 204), (status = 403, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError)))]
pub async fn delete_pack(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    svc::delete_pack(&st, &user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Import a `.pack.toml` manifest (human session: global for admin/operator, personal for members).
#[utoipa::path(post, path = "/api/packs/import", tag = "packs",
    params(PackImportQuery),
    request_body(content = String, content_type = "application/toml"),
    responses((status = 200, body = SoftwarePack), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn import_pack(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiQuery(q): ApiQuery<PackImportQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<ApiJson<SoftwarePack>> {
    user.require_human_session()?;
    let (raw, opts) = extract_toml_import(&headers, &body, &q)?;
    Ok(ApiJson(
        svc::import_pack_toml(&st, &user, &raw, &opts).await?,
    ))
}

/// Export a software pack as canonical `.pack.toml` (owner, admin, or global operator human session).
#[utoipa::path(get, path = "/api/packs/{id}/export", tag = "packs",
    params(("id" = Uuid, Path, description = "Software pack ID")),
    responses((status = 200, content_type = "application/toml", body = String),
        (status = 403, body = lab_core::ApiError), (status = 404, body = lab_core::ApiError)))]
pub async fn export_pack(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<impl IntoResponse> {
    user.require_human_session()?;
    let (file_name, toml) = svc::export_pack_toml(&st, &user, id).await?;
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "application/toml; charset=utf-8".to_owned(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{file_name}\""),
            ),
        ],
        toml,
    ))
}

/// Sync `.pack.toml` and `.runbook.toml` manifests from configured `packs_dir` (admin/operator human session only).
#[utoipa::path(post, path = "/api/packs/sync", tag = "packs",
    responses((status = 200, body = PackSyncResponse), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn sync_packs(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<PackSyncResponse>> {
    user.require_human_session()?;
    Ok(ApiJson(svc::sync_packs(&st, &user).await?))
}

/// Upload a pack-level installer artifact (< 64 MiB direct PUT; pack owner, admin, or global operator human session).
#[utoipa::path(put, path = "/api/packs/{id}/artifacts/{os}", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Software pack ID"),
        ("os" = String, Path, description = "windows, linux, or mac_os"),
        UploadPackArtifactQuery,
    ),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses((status = 200, body = PackArtifactInfo), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn upload_pack_artifact(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, os)): ApiPath<(Uuid, String)>,
    ApiQuery(q): ApiQuery<UploadPackArtifactQuery>,
    body: Body,
) -> AppResult<ApiJson<PackArtifactInfo>> {
    user.require_human_session()?;
    Ok(ApiJson(
        svc::upload_pack_artifact(&st, &user, id, &os, &q.file_name, body).await?,
    ))
}

/// Download and cache a pack-level installer artifact from its configured URL (pack owner, admin, or global operator human session).
#[utoipa::path(post, path = "/api/packs/{id}/artifacts/{os}/download", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Software pack ID"),
        ("os" = String, Path, description = "windows, linux, or mac_os"),
    ),
    request_body = Option<DownloadPackArtifactRequest>,
    responses((status = 200, body = PackArtifactInfo), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError), (status = 502, body = lab_core::ApiError)))]
pub async fn download_pack_artifact(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, os)): ApiPath<(Uuid, String)>,
    OptionalApiJson(req): OptionalApiJson<DownloadPackArtifactRequest>,
) -> AppResult<ApiJson<PackArtifactInfo>> {
    user.require_human_session()?;
    Ok(ApiJson(
        svc::download_pack_artifact(&st, &user, id, &os, req.url.as_deref()).await?,
    ))
}

// ===========================================================================
// Pack Profiles
// ===========================================================================

/// List pack profiles (non-`member_visible` params stripped for members and API tokens).
#[utoipa::path(get, path = "/api/pack-profiles", tag = "packs",
    params(ListPackProfilesQuery),
    responses((status = 200, body = Vec<PackProfile>)))]
pub async fn list_profiles(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiQuery(q): ApiQuery<ListPackProfilesQuery>,
) -> AppResult<ApiJson<Vec<PackProfile>>> {
    Ok(ApiJson(svc::list_profiles(&st, &user, q.pack_id).await?))
}

/// Inspect one pack profile (secrets are never returned; non-`member_visible` params stripped for members/tokens).
#[utoipa::path(get, path = "/api/pack-profiles/{id}", tag = "packs",
    params(("id" = Uuid, Path, description = "Pack profile ID")),
    responses((status = 200, body = PackProfile), (status = 404, body = lab_core::ApiError)))]
pub async fn get_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<PackProfile>> {
    Ok(ApiJson(svc::get_profile(&st, &user, id).await?))
}

/// Create a global or personal pack profile with AEAD-sealed secrets (human session only).
#[utoipa::path(post, path = "/api/pack-profiles", tag = "packs",
    request_body = CreatePackProfileRequest,
    responses((status = 201, body = PackProfile), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError), (status = 409, body = lab_core::ApiError)))]
pub async fn create_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<PackProfile>)> {
    user.require_human_session()?;
    let req: CreatePackProfileRequest = parse_body_no_echo(&body)?;
    let profile = svc::create_profile(&st, &user, &req).await?;
    Ok((StatusCode::CREATED, ApiJson(profile)))
}

/// Update a pack profile (owner, admin, or global operator human session).
#[utoipa::path(patch, path = "/api/pack-profiles/{id}", tag = "packs",
    params(("id" = Uuid, Path, description = "Pack profile ID")),
    request_body = UpdatePackProfileRequest,
    responses((status = 200, body = PackProfile), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn update_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<PackProfile>> {
    user.require_human_session()?;
    let req: UpdatePackProfileRequest = parse_body_no_echo(&body)?;
    Ok(ApiJson(svc::update_profile(&st, &user, id, &req).await?))
}

/// Delete a pack profile (owner, admin, or global operator human session).
#[utoipa::path(delete, path = "/api/pack-profiles/{id}", tag = "packs",
    params(("id" = Uuid, Path, description = "Pack profile ID")),
    responses((status = 204), (status = 403, body = lab_core::ApiError)))]
pub async fn delete_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    svc::delete_profile(&st, &user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Reveal one sealed secret parameter on a pack profile (profile owner or global admin/operator human session; audited).
#[utoipa::path(post, path = "/api/pack-profiles/{id}/secrets/{key}/reveal", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Pack profile ID"),
        ("key" = String, Path, description = "Secret parameter key"),
    ),
    responses((status = 200, body = RevealPackSecretResponse),
        (status = 403, body = lab_core::ApiError), (status = 404, body = lab_core::ApiError)))]
pub async fn reveal_secret(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, key)): ApiPath<(Uuid, String)>,
) -> AppResult<ApiJson<RevealPackSecretResponse>> {
    user.require_human_session()?;
    Ok(ApiJson(
        svc::reveal_profile_secret(&st, &user, id, &key).await?,
    ))
}

/// Upload a profile-level artifact override (< 64 MiB direct PUT; profile owner, admin, or global operator human session).
#[utoipa::path(put, path = "/api/pack-profiles/{id}/artifacts/{os}", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Pack profile ID"),
        ("os" = String, Path, description = "windows, linux, or mac_os"),
        UploadPackArtifactQuery,
    ),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses((status = 200, body = PackArtifactInfo), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn upload_profile_artifact(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, os)): ApiPath<(Uuid, String)>,
    ApiQuery(q): ApiQuery<UploadPackArtifactQuery>,
    body: Body,
) -> AppResult<ApiJson<PackArtifactInfo>> {
    user.require_human_session()?;
    Ok(ApiJson(
        svc::upload_profile_artifact(&st, &user, id, &os, &q.file_name, body).await?,
    ))
}

/// Download and cache a profile-level artifact override (profile owner, admin, or global operator human session).
#[utoipa::path(post, path = "/api/pack-profiles/{id}/artifacts/{os}/download", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Pack profile ID"),
        ("os" = String, Path, description = "windows, linux, or mac_os"),
    ),
    request_body = Option<DownloadPackArtifactRequest>,
    responses((status = 200, body = PackArtifactInfo), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError), (status = 502, body = lab_core::ApiError)))]
pub async fn download_profile_artifact(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, os)): ApiPath<(Uuid, String)>,
    OptionalApiJson(req): OptionalApiJson<DownloadPackArtifactRequest>,
) -> AppResult<ApiJson<PackArtifactInfo>> {
    user.require_human_session()?;
    Ok(ApiJson(
        svc::download_profile_artifact(&st, &user, id, &os, req.url.as_deref()).await?,
    ))
}

// ===========================================================================
// Per-machine pack operations
// ===========================================================================

/// List all software packs recorded on a machine with structured health and checklist details.
#[utoipa::path(get, path = "/api/machines/{id}/packs", tag = "packs",
    params(("id" = Uuid, Path, description = "Machine ID")),
    responses((status = 200, body = Vec<MachinePackDetail>), (status = 404, body = lab_core::ApiError)))]
pub async fn list_machine_packs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Vec<MachinePackDetail>>> {
    Ok(ApiJson(svc::list_machine_packs(&st, &user, id).await?))
}

/// Install a software pack onto a running machine (`lab:packs`).
#[utoipa::path(post, path = "/api/machines/{id}/packs/{pack_id}/install", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("pack_id" = Uuid, Path, description = "Software pack ID"),
    ),
    request_body = InstallPackRequest,
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError)))]
pub async fn install_pack(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, pack_id)): ApiPath<(Uuid, Uuid)>,
    OptionalApiJson(req): OptionalApiJson<InstallPackRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::start_install_pack(&st, &user, id, pack_id, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Uninstall a software pack from a running machine (`lab:packs`).
#[utoipa::path(post, path = "/api/machines/{id}/packs/{pack_id}/uninstall", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("pack_id" = Uuid, Path, description = "Software pack ID"),
    ),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn uninstall_pack(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, pack_id)): ApiPath<(Uuid, Uuid)>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::start_uninstall_pack(&st, &user, id, pack_id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Probe a software pack's health inside a running machine (`lab:packs`).
#[utoipa::path(post, path = "/api/machines/{id}/packs/{pack_id}/check", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("pack_id" = Uuid, Path, description = "Software pack ID"),
    ),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn check_pack(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, pack_id)): ApiPath<(Uuid, Uuid)>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::start_check_pack(&st, &user, id, pack_id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Collect scrubbed diagnostic logs for a pack into a downloadable zip (`lab:packs`).
#[utoipa::path(post, path = "/api/machines/{id}/packs/{pack_id}/logs", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("pack_id" = Uuid, Path, description = "Software pack ID"),
    ),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn collect_pack_logs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, pack_id)): ApiPath<(Uuid, Uuid)>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::start_collect_pack_logs(&st, &user, id, pack_id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Download a collected scrubbed pack diagnostic logs zip (`lab:packs`).
#[utoipa::path(get, path = "/api/machines/{id}/packs/{pack_id}/logs/{job_id}", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("pack_id" = Uuid, Path, description = "Software pack ID"),
        ("job_id" = Uuid, Path, description = "Log collection job ID"),
    ),
    responses((status = 200, content_type = "application/zip", body = Vec<u8>),
        (status = 404, body = lab_core::ApiError)))]
pub async fn download_pack_logs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, pack_id, job_id)): ApiPath<(Uuid, Uuid, Uuid)>,
) -> AppResult<impl IntoResponse> {
    let (file, len, name) = svc::open_pack_logs_zip(&st, &user, id, pack_id, job_id).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_owned()),
            (header::CONTENT_LENGTH, len.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        Body::from_stream(tokio_util::io::ReaderStream::new(file)),
    ))
}

/// Tick or untick one guided checklist step (`lab:packs`).
#[utoipa::path(post, path = "/api/machines/{id}/packs/{pack_id}/guided-step", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("pack_id" = Uuid, Path, description = "Software pack ID"),
    ),
    request_body = GuidedStepTickRequest,
    responses((status = 200, body = MachinePackDetail), (status = 400, body = lab_core::ApiError)))]
pub async fn guided_step(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, pack_id)): ApiPath<(Uuid, Uuid)>,
    ApiJson(req): ApiJson<GuidedStepTickRequest>,
) -> AppResult<ApiJson<MachinePackDetail>> {
    Ok(ApiJson(
        svc::guided_step(&st, &user, id, pack_id, &req).await?,
    ))
}

/// Mark all guided checklist steps done (`lab:packs`).
#[utoipa::path(post, path = "/api/machines/{id}/packs/{pack_id}/guided-complete", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("pack_id" = Uuid, Path, description = "Software pack ID"),
    ),
    request_body = GuidedPackCompleteRequest,
    responses((status = 200, body = MachinePackDetail), (status = 400, body = lab_core::ApiError)))]
pub async fn guided_complete(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, pack_id)): ApiPath<(Uuid, Uuid)>,
    OptionalApiJson(req): OptionalApiJson<GuidedPackCompleteRequest>,
) -> AppResult<ApiJson<MachinePackDetail>> {
    Ok(ApiJson(
        svc::guided_complete(&st, &user, id, pack_id, &req).await?,
    ))
}

/// Run a Day-2 custom action defined on a software pack (`lab:packs`).
#[utoipa::path(post, path = "/api/machines/{id}/packs/{pack_id}/actions/{action_slug}", tag = "packs",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("pack_id" = Uuid, Path, description = "Software pack ID"),
        ("action_slug" = String, Path, description = "Action slug"),
    ),
    request_body = RunPackActionRequest,
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError)))]
pub async fn run_pack_action(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, pack_id, action_slug)): ApiPath<(Uuid, Uuid, String)>,
    OptionalApiJson(req): OptionalApiJson<RunPackActionRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::start_pack_action(&st, &user, id, pack_id, &action_slug, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}
