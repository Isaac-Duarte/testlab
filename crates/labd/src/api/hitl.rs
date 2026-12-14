//! HTTP handlers for `HITL` takeover/approval gates, vault-backed secret typing, and out-of-band
//! verifier Runbooks:
//!
//! * `POST /api/machines/{id}/type-secret` — inject an admin-managed secret while pausing recordings
//! * `POST /api/machines/{id}/hitl/request` — pause agent input and request human takeover/approval
//! * `GET  /api/machines/{id}/hitl/{approval_id}` — poll a `HITL` approval record
//! * `GET  /api/machines/{id}/hitl` — list recent `HITL` approvals and active pause state
//! * `POST /api/machines/{id}/hitl/{approval_id}/takeover` — human-only console takeover ack
//! * `POST /api/machines/{id}/hitl/{approval_id}/resume` — human-only resolve & resume agent
//! * `POST /api/machines/{id}/verify-runbook` — run out-of-band verifier Runbook under input lock

use axum::body::Bytes;
use axum::extract::State;
use lab_core::{GuestTypeSecretRequest, HitlApproval, HitlRequest};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult, parse_body_no_echo};
use crate::packs::verify::{self, VerifyRunbookRequest, VerifyRunbookResponse};
use crate::services::hitl::{self, HitlMachineState, HitlResumeRequest};
use crate::services::secret_input::{self, TypeSecretResponse};
use crate::state::AppState;

/// Sub-router mounting all `HITL`, vault-backed secret typing, and verifier Runbook endpoints.
pub(crate) fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(type_secret))
        .routes(routes!(request_human))
        .routes(routes!(list_approvals))
        .routes(routes!(get_approval))
        .routes(routes!(takeover))
        .routes(routes!(resume))
        .routes(routes!(verify_runbook))
}

/// Inject an admin-managed vault/pack/runbook secret into a running guest while atomically pausing
/// active `.guac` recordings (never reveals plaintext).
#[utoipa::path(post, path = "/machines/{id}/type-secret", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), request_body = GuestTypeSecretRequest, responses((status = 200, body = TypeSecretResponse)))]
pub async fn type_secret(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuestTypeSecretRequest>,
) -> AppResult<ApiJson<TypeSecretResponse>> {
    Ok(ApiJson(
        secret_input::type_secret(&st, &user, id, &req).await?,
    ))
}

/// Pause agent input on a machine and open a pollable `HITL` approval / takeover gate.
#[utoipa::path(post, path = "/machines/{id}/hitl/request", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), request_body = HitlRequest, responses((status = 200, body = HitlApproval)))]
pub async fn request_human(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<HitlRequest>,
) -> AppResult<ApiJson<HitlApproval>> {
    Ok(ApiJson(hitl::request_human(&st, &user, id, &req).await?))
}

/// List recent `HITL` approvals and active pause state for a machine.
#[utoipa::path(get, path = "/machines/{id}/hitl", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), responses((status = 200, body = HitlMachineState)))]
pub async fn list_approvals(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<HitlMachineState>> {
    Ok(ApiJson(hitl::list_approvals(&st, &user, id).await?))
}

/// Poll one `HITL` approval record by id.
#[utoipa::path(get, path = "/machines/{id}/hitl/{approval_id}", tag = "machines", params(("id" = Uuid, Path, description = "Machine id"), ("approval_id" = Uuid, Path, description = "HITL approval id")), responses((status = 200, body = HitlApproval)))]
pub async fn get_approval(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, approval_id)): ApiPath<(Uuid, Uuid)>,
) -> AppResult<ApiJson<HitlApproval>> {
    Ok(ApiJson(
        hitl::get_approval(&st, &user, id, approval_id).await?,
    ))
}

/// Human-only: acknowledge live console takeover for a pending `HITL` approval gate.
#[utoipa::path(post, path = "/machines/{id}/hitl/{approval_id}/takeover", tag = "machines", params(("id" = Uuid, Path, description = "Machine id"), ("approval_id" = Uuid, Path, description = "HITL approval id")), responses((status = 200, body = HitlApproval)))]
pub async fn takeover(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, approval_id)): ApiPath<(Uuid, Uuid)>,
) -> AppResult<ApiJson<HitlApproval>> {
    Ok(ApiJson(hitl::takeover(&st, &user, id, approval_id).await?))
}

/// Human-only: resolve a pending `HITL` approval (`approved` or `denied`) and clear pause state.
#[utoipa::path(post, path = "/machines/{id}/hitl/{approval_id}/resume", tag = "machines", params(("id" = Uuid, Path, description = "Machine id"), ("approval_id" = Uuid, Path, description = "HITL approval id")), request_body = HitlResumeRequest, responses((status = 200, body = HitlApproval)))]
pub async fn resume(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, approval_id)): ApiPath<(Uuid, Uuid)>,
    ApiJson(req): ApiJson<HitlResumeRequest>,
) -> AppResult<ApiJson<HitlApproval>> {
    Ok(ApiJson(
        hitl::resume(&st, &user, id, approval_id, &req).await?,
    ))
}

/// Run an out-of-band verifier Runbook while locking agent input, returning its structured
/// `$LAB_RESULT_FILE` verdict.
#[utoipa::path(post, path = "/machines/{id}/verify-runbook", tag = "machines", params(("id" = Uuid, Path, description = "Machine id")), request_body = VerifyRunbookRequest, responses((status = 200, body = VerifyRunbookResponse)))]
pub async fn verify_runbook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<VerifyRunbookResponse>> {
    let req: VerifyRunbookRequest = parse_body_no_echo(&body)?;
    Ok(ApiJson(verify::verify_runbook(&st, &user, id, &req).await?))
}
