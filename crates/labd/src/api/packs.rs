//! Thin HTTP handlers for Software Packs, Pack Profiles, Artifacts, Guided Checklists, and
//! per-machine pack lifecycle operations (§9.8).

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use lab_core::{
    CreatePackProfileRequest, CreatePackRequest, DownloadPackArtifactRequest,
    GuidedPackCompleteRequest, GuidedStepTickRequest, ImportTomlRequest, InstallPackRequest, Job,
    LabError, LabResult, MachinePackDetail, PackArtifactInfo, PackProfile, PackSyncResponse,
    RevealPackSecretResponse, RunPackActionRequest, SoftwarePack, SoftwarePackSummary,
    UpdatePackProfileRequest, UpdatePackRequest, UploadPackArtifactQuery,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::services::packs as svc;
use crate::state::AppState;

/// Parse a JSON body without echoing secret values in `400` validation errors (§9.3).
pub(crate) fn parse_body_no_echo<T: DeserializeOwned>(body: &Bytes) -> LabResult<T> {
    serde_json::from_slice(body).map_err(|e| {
        let what = match e.classify() {
            serde_json::error::Category::Data => {
                let t = e.to_string();
                if let Some(i) = t.find("missing field") {
                    t[i..].split(" at line").next().unwrap_or("").to_owned()
                } else if let Some(i) = t.find("unknown field") {
                    t[i..].split(" at line").next().unwrap_or("").to_owned()
                } else {
                    "a field has the wrong type or value".to_owned()
                }
            }
            _ => "it isn't valid JSON".to_owned(),
        };
        LabError::invalid(
            format!("Invalid request body: {what}"),
            Some("Check the request against /api/openapi.json."),
        )
    })
}

/// Extract TOML manifest text from either raw TOML (`text/plain`, `application/toml`) or JSON
/// (`{"toml": "..."}`).
pub(crate) fn extract_toml_body(headers: &HeaderMap, body: &Bytes) -> LabResult<String> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ct.contains("application/json") {
        let parsed: ImportTomlRequest = parse_body_no_echo(body)?;
        return Ok(parsed.toml);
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
        return Ok(parsed.toml);
    }
    Ok(text.to_owned())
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

/// List all configured software packs (sanitized summaries).
#[utoipa::path(get, path = "/api/packs", tag = "packs",
    responses((status = 200, body = Vec<SoftwarePackSummary>)))]
pub async fn list_packs(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<Vec<SoftwarePackSummary>>> {
    Ok(ApiJson(svc::list_packs(&st).await?))
}

/// Inspect one software pack (script bodies stripped for members and API tokens).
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

/// Create a software pack (admin human session only).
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

/// Update a software pack (admin human session only; `GitOps` packs are read-only).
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

/// Delete a software pack (admin human session only).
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

/// Import a `.pack.toml` manifest (admin human session only).
#[utoipa::path(post, path = "/api/packs/import", tag = "packs",
    request_body(content = String, content_type = "application/toml"),
    responses((status = 200, body = SoftwarePack), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn import_pack(
    State(st): State<AppState>,
    user: CurrentUser,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<ApiJson<SoftwarePack>> {
    user.require_human_session()?;
    let raw = extract_toml_body(&headers, &body)?;
    Ok(ApiJson(svc::import_pack_toml(&st, &user, &raw).await?))
}

/// Export a software pack as canonical `.pack.toml` (admin human session only).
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

/// Sync `.pack.toml` and `.runbook.toml` manifests from configured `packs_dir` (admin human session only).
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

/// Upload a pack-level installer artifact (< 64 MiB direct PUT; admin human session only).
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

/// Download and cache a pack-level installer artifact from its configured URL (admin human session only).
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
    body: Bytes,
) -> AppResult<ApiJson<PackArtifactInfo>> {
    user.require_human_session()?;
    let req: DownloadPackArtifactRequest = if body.is_empty() {
        DownloadPackArtifactRequest::default()
    } else {
        parse_body_no_echo(&body)?
    };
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

/// Create a pack profile with AEAD-sealed secrets (admin human session only).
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

/// Update a pack profile (admin human session only).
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

/// Delete a pack profile (admin human session only).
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

/// Reveal one sealed secret parameter on a pack profile (admin human session only; audited).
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

/// Upload a profile-level artifact override (< 64 MiB direct PUT; admin human session only).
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

/// Download and cache a profile-level artifact override (admin human session only).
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
    body: Bytes,
) -> AppResult<ApiJson<PackArtifactInfo>> {
    user.require_human_session()?;
    let req: DownloadPackArtifactRequest = if body.is_empty() {
        DownloadPackArtifactRequest::default()
    } else {
        parse_body_no_echo(&body)?
    };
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
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let req: InstallPackRequest = if body.is_empty() {
        InstallPackRequest::default()
    } else {
        parse_body_no_echo(&body)?
    };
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
    body: Bytes,
) -> AppResult<ApiJson<MachinePackDetail>> {
    let req: GuidedPackCompleteRequest = if body.is_empty() {
        GuidedPackCompleteRequest::default()
    } else {
        parse_body_no_echo(&body)?
    };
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
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let req: RunPackActionRequest = if body.is_empty() {
        RunPackActionRequest::default()
    } else {
        parse_body_no_echo(&body)?
    };
    let job = svc::start_pack_action(&st, &user, id, pack_id, &action_slug, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}
