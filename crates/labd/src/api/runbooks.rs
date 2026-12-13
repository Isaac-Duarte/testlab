//! Thin HTTP handlers for standalone Runbook Scripts (§9.8).

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use lab_core::{
    CreateRunbookRequest, Job, PackImportQuery, RunRunbookRequest, RunbookRunResult, RunbookScript,
    UpdateRunbookRequest,
};
use uuid::Uuid;

use super::packs::extract_toml_import;
use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult, OptionalApiJson, parse_body_no_echo};
use crate::services::runbooks as svc;
use crate::state::AppState;

/// List all runbook scripts visible to the caller (script bodies stripped unless owner, admin, or global operator human session).
#[utoipa::path(get, path = "/api/runbooks", tag = "runbooks",
    responses((status = 200, body = Vec<RunbookScript>)))]
pub async fn list_runbooks(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<RunbookScript>>> {
    Ok(ApiJson(svc::list_runbooks(&st, &user).await?))
}

/// Inspect one runbook script (script bodies stripped unless owner, admin, or global operator human session).
#[utoipa::path(get, path = "/api/runbooks/{id}", tag = "runbooks",
    params(("id" = Uuid, Path, description = "Runbook script ID")),
    responses((status = 200, body = RunbookScript), (status = 404, body = lab_core::ApiError)))]
pub async fn get_runbook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<RunbookScript>> {
    Ok(ApiJson(svc::get_runbook(&st, &user, id).await?))
}

/// Create a global (admin/operator) or personal user runbook script (human session only).
#[utoipa::path(post, path = "/api/runbooks", tag = "runbooks",
    request_body = CreateRunbookRequest,
    responses((status = 201, body = RunbookScript), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError), (status = 409, body = lab_core::ApiError)))]
pub async fn create_runbook(
    State(st): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<RunbookScript>)> {
    user.require_human_session()?;
    let req: CreateRunbookRequest = parse_body_no_echo(&body)?;
    let rb = svc::create_runbook(&st, &user, &req).await?;
    Ok((StatusCode::CREATED, ApiJson(rb)))
}

/// Update a runbook script and/or rotate its sealed secrets (owner, admin, or global operator human session).
#[utoipa::path(patch, path = "/api/runbooks/{id}", tag = "runbooks",
    params(("id" = Uuid, Path, description = "Runbook script ID")),
    request_body = UpdateRunbookRequest,
    responses((status = 200, body = RunbookScript), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn update_runbook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<RunbookScript>> {
    user.require_human_session()?;
    let req: UpdateRunbookRequest = parse_body_no_echo(&body)?;
    Ok(ApiJson(svc::update_runbook(&st, &user, id, &req).await?))
}

/// Delete a runbook script (owner, admin, or global operator human session).
#[utoipa::path(delete, path = "/api/runbooks/{id}", tag = "runbooks",
    params(("id" = Uuid, Path, description = "Runbook script ID")),
    responses((status = 204), (status = 403, body = lab_core::ApiError)))]
pub async fn delete_runbook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    svc::delete_runbook(&st, &user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Import a `.runbook.toml` manifest (human session: global for admin/operator, personal for members).
#[utoipa::path(post, path = "/api/runbooks/import", tag = "runbooks",
    params(PackImportQuery),
    request_body(content = String, content_type = "application/toml"),
    responses((status = 200, body = RunbookScript), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn import_runbook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiQuery(q): ApiQuery<PackImportQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<ApiJson<RunbookScript>> {
    user.require_human_session()?;
    let (raw, opts) = extract_toml_import(&headers, &body, &q)?;
    Ok(ApiJson(
        svc::import_runbook_toml(&st, &user, &raw, &opts).await?,
    ))
}

/// Export a runbook script as canonical `.runbook.toml` (owner, admin, or global operator human session).
#[utoipa::path(get, path = "/api/runbooks/{id}/export", tag = "runbooks",
    params(("id" = Uuid, Path, description = "Runbook script ID")),
    responses((status = 200, content_type = "application/toml", body = String),
        (status = 403, body = lab_core::ApiError), (status = 404, body = lab_core::ApiError)))]
pub async fn export_runbook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<impl IntoResponse> {
    user.require_human_session()?;
    let (file_name, toml) = svc::export_runbook_toml(&st, &user, id).await?;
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

/// Execute a standalone runbook script on a running machine (`lab:packs`).
#[utoipa::path(post, path = "/api/machines/{id}/runbooks/{slug}/run", tag = "runbooks",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("slug" = String, Path, description = "Runbook slug"),
    ),
    request_body = RunRunbookRequest,
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError)))]
pub async fn run_runbook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, slug)): ApiPath<(Uuid, String)>,
    OptionalApiJson(req): OptionalApiJson<RunRunbookRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::start_run_runbook(&st, &user, id, &slug, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Retrieve structured scrubbed output for a completed runbook job (`lab:packs`).
#[utoipa::path(get, path = "/api/machines/{id}/runbooks/runs/{job_id}", tag = "runbooks",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("job_id" = Uuid, Path, description = "Runbook job ID"),
    ),
    responses((status = 200, body = RunbookRunResult), (status = 404, body = lab_core::ApiError)))]
pub async fn get_runbook_result(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, job_id)): ApiPath<(Uuid, Uuid)>,
) -> AppResult<ApiJson<RunbookRunResult>> {
    Ok(ApiJson(
        svc::get_runbook_result(&st, &user, id, job_id).await?,
    ))
}

/// Download a diagnostic bundle zip produced by a runbook (`lab:packs`).
#[utoipa::path(get, path = "/api/machines/{id}/runbooks/bundles/{job_id}", tag = "runbooks",
    params(
        ("id" = Uuid, Path, description = "Machine ID"),
        ("job_id" = Uuid, Path, description = "Runbook job ID"),
    ),
    responses((status = 200, content_type = "application/zip", body = Vec<u8>),
        (status = 404, body = lab_core::ApiError)))]
pub async fn download_runbook_bundle(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, job_id)): ApiPath<(Uuid, Uuid)>,
) -> AppResult<impl IntoResponse> {
    let (file, len, name) = svc::open_runbook_bundle_zip(&st, &user, id, job_id).await?;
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
