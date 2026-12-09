//! Thin HTTP handlers for ControlUp agent profiles and per-machine agent operations.
//!
//! Validation, profile storage, installer handling, guided checklists, and job orchestration
//! live in [`crate::services::agent`].

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use lab_core::{
    AgentProfile, CreateAgentProfileRequest, GuidedCompleteRequest, GuidedStepRequest,
    InstallAgentRequest, Job, LabError, LabResult, MachineAgent, RevealCodeResponse,
    UpdateAgentProfileRequest, UploadInstallerQuery,
};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::services::agent as svc;
use crate::state::AppState;

pub use crate::agent::installer::MAX_INSTALLER_BYTES;

/// Parse a JSON body without echoing its values in errors (it may hold a registration code).
fn parse_body<T: DeserializeOwned>(body: &Bytes) -> LabResult<T> {
    serde_json::from_slice(body).map_err(|e| {
        let what = match e.classify() {
            serde_json::error::Category::Data => {
                let t = e.to_string();
                match t.find("missing field") {
                    Some(i) => t[i..].split(" at line").next().unwrap_or("").to_owned(),
                    None => "a field has the wrong type or value".to_owned(),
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

// ---------- profiles ----------

/// Every agent profile. Members get names and per-OS methods only.
#[utoipa::path(get, path = "/api/agent-profiles", tag = "agent",
    responses((status = 200, body = Vec<AgentProfile>)))]
pub async fn list_profiles(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<AgentProfile>>> {
    Ok(ApiJson(svc::list_profiles(&st, &user).await?))
}

#[utoipa::path(get, path = "/api/agent-profiles/{id}", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id")),
    responses((status = 200, body = AgentProfile), (status = 404, body = lab_core::ApiError)))]
pub async fn get_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<AgentProfile>> {
    Ok(ApiJson(svc::get_profile(&st, &user, id).await?))
}

/// Admins: a new profile. Omitted OSes get the defaults (Windows automatic msiexec, Linux
/// off, ChromeOS guided without steps, macOS off). The code is stored encrypted.
#[utoipa::path(post, path = "/api/agent-profiles", tag = "agent",
    request_body = CreateAgentProfileRequest,
    responses((status = 201, body = AgentProfile), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn create_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<AgentProfile>)> {
    user.require_admin()?;
    let req: CreateAgentProfileRequest = parse_body(&body)?;
    let profile = svc::create_profile(&st, &user, &req).await?;
    Ok((StatusCode::CREATED, ApiJson(profile)))
}

/// Admins: change a profile. A new `code` replaces the stored one.
#[utoipa::path(patch, path = "/api/agent-profiles/{id}", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id")),
    request_body = UpdateAgentProfileRequest,
    responses((status = 200, body = AgentProfile), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn update_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<AgentProfile>> {
    user.require_admin()?;
    let req: UpdateAgentProfileRequest = parse_body(&body)?;
    Ok(ApiJson(svc::update_profile(&st, &user, id, &req).await?))
}

/// Admins: delete a profile and its installers. Machines that used it keep their agent;
/// they just no longer point at a profile.
#[utoipa::path(delete, path = "/api/agent-profiles/{id}", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id")),
    responses((status = 204), (status = 403, body = lab_core::ApiError)))]
pub async fn delete_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    svc::delete_profile(&st, &user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Admins: show the registration code. Every reveal is audit-logged (ADR-0002 #6).
#[utoipa::path(post, path = "/api/agent-profiles/{id}/reveal-code", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id")),
    responses((status = 200, body = RevealCodeResponse), (status = 403, body = lab_core::ApiError)))]
pub async fn reveal_code(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<RevealCodeResponse>> {
    Ok(ApiJson(svc::reveal_code(&st, &user, id).await?))
}

/// Admins: upload the installer for one OS (the raw file as the body). Replaces any
/// earlier installer for that OS.
#[utoipa::path(put, path = "/api/agent-profiles/{id}/installers/{os}", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id"),
        ("os" = String, Path, description = "windows, linux, chrome_os or mac_os"),
        UploadInstallerQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses((status = 200, body = AgentProfile), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn upload_installer(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, os)): ApiPath<(Uuid, String)>,
    ApiQuery(q): ApiQuery<UploadInstallerQuery>,
    body: Body,
) -> AppResult<ApiJson<AgentProfile>> {
    Ok(ApiJson(
        svc::upload_installer(&st, &user, id, &os, &q.file_name, body).await?,
    ))
}

/// Admins: download the latest installer for one OS from the profile's download address
/// (ControlUp's official one by default), check it, and keep it. Switches the OS to
/// "download latest" (installs then refresh it when it's a day old).
#[utoipa::path(post, path = "/api/agent-profiles/{id}/installers/{os}/download", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id"),
        ("os" = String, Path, description = "windows, linux or mac_os")),
    responses((status = 200, body = AgentProfile), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError), (status = 502, body = lab_core::ApiError)))]
pub async fn download_installer(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, os)): ApiPath<(Uuid, String)>,
) -> AppResult<ApiJson<AgentProfile>> {
    Ok(ApiJson(svc::download_installer(&st, &user, id, &os).await?))
}

// ---------- machines ----------

#[utoipa::path(get, path = "/api/machines/{id}/agent", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = MachineAgent), (status = 404, body = lab_core::ApiError)))]
pub async fn machine_agent(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<MachineAgent>> {
    Ok(ApiJson(svc::machine_agent(&st, &user, id).await?))
}

/// Install the agent (Windows, Linux): takes a "before-agent" snapshot first, then copies
/// the installer in and runs the profile's silent-install command.
#[utoipa::path(post, path = "/api/machines/{id}/agent/install", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = InstallAgentRequest,
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError, description = "Not running, or busy"),
        (status = 422, body = lab_core::ApiError, description = "Not a Windows or Linux machine")))]
pub async fn install_agent(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<InstallAgentRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::install_agent(&st, &user, id, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

#[utoipa::path(post, path = "/api/machines/{id}/agent/uninstall", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn uninstall_agent(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::uninstall_agent(&st, &user, id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

#[utoipa::path(post, path = "/api/machines/{id}/agent/check", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn check_agent(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::check_agent(&st, &user, id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Collect the installer's and agent's logs into a zip (secrets scrubbed). Download it
/// from `logs.download_url` of `GET /api/machines/{id}/agent` when the job is done.
#[utoipa::path(post, path = "/api/machines/{id}/agent/logs", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn collect_logs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::collect_logs(&st, &user, id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Download the newest collected-logs zip.
#[utoipa::path(get, path = "/api/machines/{id}/agent/logs/{job_id}", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id"), ("job_id" = Uuid, Path, description = "The collect_logs job")),
    responses((status = 200, content_type = "application/zip", body = Vec<u8>),
        (status = 404, body = lab_core::ApiError)))]
pub async fn download_logs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, job_id)): ApiPath<(Uuid, Uuid)>,
) -> AppResult<impl IntoResponse> {
    let (f, len, name) = svc::open_logs_zip(&st, &user, id, job_id).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_owned()),
            (header::CONTENT_LENGTH, len.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        Body::from_stream(tokio_util::io::ReaderStream::new(f)),
    ))
}

/// Tick or untick one guided step. Ticking the last one marks the agent installed.
#[utoipa::path(post, path = "/api/machines/{id}/agent/guided-step", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = GuidedStepRequest,
    responses((status = 200, body = MachineAgent), (status = 400, body = lab_core::ApiError)))]
pub async fn guided_step(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuidedStepRequest>,
) -> AppResult<ApiJson<MachineAgent>> {
    Ok(ApiJson(svc::guided_step(&st, &user, id, &req).await?))
}

/// Tick every guided step (marks the agent installed).
#[utoipa::path(post, path = "/api/machines/{id}/agent/guided-complete", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = GuidedCompleteRequest,
    responses((status = 200, body = MachineAgent), (status = 400, body = lab_core::ApiError)))]
pub async fn guided_complete(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuidedCompleteRequest>,
) -> AppResult<ApiJson<MachineAgent>> {
    Ok(ApiJson(svc::guided_complete(&st, &user, id, &req).await?))
}
