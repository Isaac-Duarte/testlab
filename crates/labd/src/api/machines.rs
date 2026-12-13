//! Thin HTTP handlers for `/api/machines*`.
//!
//! Access control, quota/RAM admission, and asynchronous job orchestration live in
//! [`crate::services::machines`].

use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{
    AttachMediaRequest, AttachedMedia, CloneMachineRequest, CreateMachineRequest,
    CreateMachineResponse, CreateMachinesRequest, CreateMachinesResponse, DeleteMachineRequest,
    EjectMediaRequest, Job, ListMachinesQuery, Machine, ResizeMachineRequest, StopRequest,
    TransferMachineRequest, UpdateMachineRequest,
};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult, OptionalApiJson};
use crate::services::machines as svc;
use crate::state::AppState;

/// List machines visible to the caller, filtered by visibility, token prefix, node, group, and tag.
#[utoipa::path(get, path = "/api/machines", tag = "machines", params(ListMachinesQuery),
    responses((status = 200, body = Vec<Machine>), (status = 401, body = lab_core::ApiError)))]
pub async fn list_machines(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiQuery(q): ApiQuery<ListMachinesQuery>,
) -> AppResult<ApiJson<Vec<Machine>>> {
    let mut ms = svc::list_machines(&st).await?;
    // Enforce visibility, API token prefix, and imported-VM isolation.
    ms.retain(|m| user.check_machine_prefix(m).is_ok() && svc::can_view_machine(&user, m));
    if let Some(node_id) = q
        .node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ms.retain(|m| m.node_id == node_id);
    }
    if let Some(group_id) = q.group_id {
        ms.retain(|m| m.group_id == Some(group_id));
    }
    if let Some(tag) = q.tag.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let needle = tag.to_ascii_lowercase();
        ms.retain(|m| m.tags.iter().any(|t| t.eq_ignore_ascii_case(&needle)));
    }
    for m in &mut ms {
        m.can_control = svc::can_control_machine(&user, m);
    }
    Ok(ApiJson(ms))
}

/// Inspect one machine's current state, resources, network condition, and installed packs.
#[utoipa::path(get, path = "/api/machines/{id}", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = Machine), (status = 404, body = lab_core::ApiError)))]
pub async fn get_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Machine>> {
    Ok(ApiJson(svc::get_machine(&st, &user, id).await?))
}

/// Create a machine. Validates, checks quota and RAM, then returns 202 with a job.
#[utoipa::path(post, path = "/api/machines", tag = "machines",
    request_body = CreateMachineRequest,
    responses(
        (status = 202, body = CreateMachineResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid request or no image available"),
        (status = 409, body = lab_core::ApiError, description = "Quota or host capacity exceeded"),
    ))]
pub async fn create_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<CreateMachineRequest>,
) -> AppResult<(StatusCode, ApiJson<CreateMachineResponse>)> {
    let created = svc::create_machine(&st, &user, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(created)))
}

/// Create 2-10 machines with the same choices, named `<name>-1` to `<name>-<count>`.
/// Quota, host RAM and disk space are checked for all of them up front: if they don't all
/// fit, nothing is created and the error says how many would. The create jobs queue; at
/// most half the job workers run them at a time, so other jobs keep moving.
#[utoipa::path(post, path = "/api/machines/batch", tag = "machines",
    request_body = CreateMachinesRequest,
    responses(
        (status = 202, body = CreateMachinesResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid request, a name is taken, or no image available"),
        (status = 409, body = lab_core::ApiError, description = "Not all of them fit the quota or the host (the message says how many do)"),
    ))]
pub async fn create_machines(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(batch): ApiJson<CreateMachinesRequest>,
) -> AppResult<(StatusCode, ApiJson<CreateMachinesResponse>)> {
    let created = svc::create_machines(&st, &user, &batch).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(created)))
}

/// Rename, edit notes, or share a machine.
#[utoipa::path(patch, path = "/api/machines/{id}", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = UpdateMachineRequest,
    responses(
        (status = 200, body = Machine),
        (status = 400, body = lab_core::ApiError, description = "Invalid name, duplicate name, or notes too long"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin or token prefix mismatch"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Machine is being created or deleted"),
    ))]
pub async fn update_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<UpdateMachineRequest>,
) -> AppResult<ApiJson<Machine>> {
    Ok(ApiJson(svc::update_machine(&st, &user, id, &req).await?))
}

/// Start a stopped or hibernated machine (subject to your running-machine limit and free host RAM).
#[utoipa::path(post, path = "/api/machines/{id}/start", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError, description = "Busy, not enough RAM, or over quota")))]
pub async fn start_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::start_machine(&st, &user, id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Shut down (`force: true` = power off, or discard saved state on a hibernated machine). Body is
/// optional. A graceful stop that takes longer than `stop_timeout_secs` fails with the hint "Use Force stop."
#[utoipa::path(post, path = "/api/machines/{id}/stop", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body(content = Option<StopRequest>, description = "Optional; defaults to a graceful shutdown"),
    responses((status = 202, body = Job)))]
pub async fn stop_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    OptionalApiJson(req): OptionalApiJson<StopRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::stop_machine(&st, &user, id, req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Hibernate a running machine: save its memory state to disk and power it off (`managedSave`).
/// Starting it later resumes where it left off; Force stop discards the saved state.
#[utoipa::path(post, path = "/api/machines/{id}/hibernate", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError, description = "Not running, busy, or insufficient disk space")))]
pub async fn hibernate_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::hibernate_machine(&st, &user, id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Gracefully reboot a running machine.
#[utoipa::path(post, path = "/api/machines/{id}/reboot", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError, description = "Not running / busy")))]
pub async fn reboot_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::reboot_machine(&st, &user, id).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Resize a machine's vCPUs, memory, or virtual disk (grow-only). Stopped machines resize
/// immediately; running machines require `restart: true` to stop, resize, and start again.
#[utoipa::path(post, path = "/api/machines/{id}/resize", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = ResizeMachineRequest,
    responses(
        (status = 202, body = Job),
        (status = 400, body = lab_core::ApiError, description = "Invalid size, nothing to change, or disk shrink"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin or imported machine"),
        (status = 409, body = lab_core::ApiError, description = "Running without restart, busy, over quota, or not enough host RAM"),
    ))]
pub async fn resize_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<ResizeMachineRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::resize_machine(&st, &user, id, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Fork/clone a machine (or one of its snapshots) into a new independent machine owned by the
/// caller. Returns 202 Accepted with the new machine and clone job.
#[utoipa::path(post, path = "/api/machines/{id}/clone", tag = "machines",
    params(("id" = Uuid, Path, description = "Source machine id")),
    request_body = CloneMachineRequest,
    responses(
        (status = 202, body = CreateMachineResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid name, notes, snapshot, or expiry"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared or token prefix mismatch"),
        (status = 404, body = lab_core::ApiError, description = "Source machine or snapshot not found"),
        (status = 409, body = lab_core::ApiError, description = "Source busy/archived, over quota, or insufficient host RAM/disk"),
    ))]
pub async fn clone_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<CloneMachineRequest>,
) -> AppResult<(StatusCode, ApiJson<CreateMachineResponse>)> {
    let created = svc::clone_machine(&st, &user, id, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(created)))
}

/// List library ISO(s) currently mounted in a machine's virtual optical drive(s).
#[utoipa::path(get, path = "/api/machines/{id}/media", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses(
        (status = 200, body = Vec<AttachedMedia>),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError),
    ))]
pub async fn list_media(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Vec<AttachedMedia>>> {
    Ok(ApiJson(svc::list_media(&st, &user, id).await?))
}

/// Insert or swap a ready ISO image into a machine's virtual optical drive (running or stopped).
/// Returns 202 Accepted with an `update_media` job.
#[utoipa::path(post, path = "/api/machines/{id}/media", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = AttachMediaRequest,
    responses(
        (status = 202, body = Job),
        (status = 400, body = lab_core::ApiError, description = "Invalid ISO or target device"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine or ISO not found"),
        (status = 409, body = lab_core::ApiError, description = "Busy, hibernated, or incompatible state"),
    ))]
pub async fn attach_media(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<AttachMediaRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::attach_media(&st, &user, id, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Eject an ISO image from a machine's virtual optical drive (running or stopped). Body is optional.
#[utoipa::path(post, path = "/api/machines/{id}/media/eject", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body(content = Option<EjectMediaRequest>, description = "Optional; defaults to the first occupied optical drive"),
    responses(
        (status = 200, body = Machine),
        (status = 400, body = lab_core::ApiError, description = "Invalid target device"),
        (status = 403, body = lab_core::ApiError, description = "Not owner/admin/shared or imported machine"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
        (status = 409, body = lab_core::ApiError, description = "Busy, hibernated, or incompatible state"),
    ))]
pub async fn eject_media(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    OptionalApiJson(req): OptionalApiJson<EjectMediaRequest>,
) -> AppResult<ApiJson<Machine>> {
    Ok(ApiJson(svc::eject_media(&st, &user, id, Some(req)).await?))
}

/// Admin human-only: transfer ownership of a machine to another active non-viewer user.
#[utoipa::path(post, path = "/api/machines/{id}/transfer", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = TransferMachineRequest,
    responses(
        (status = 200, body = Machine),
        (status = 400, body = lab_core::ApiError, description = "Invalid target owner or group"),
        (status = 403, body = lab_core::ApiError, description = "Admin human session required"),
        (status = 404, body = lab_core::ApiError, description = "Machine or target owner not found"),
        (status = 409, body = lab_core::ApiError, description = "Duplicate name or target quota exceeded"),
    ))]
pub async fn transfer_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<TransferMachineRequest>,
) -> AppResult<ApiJson<Machine>> {
    Ok(ApiJson(svc::transfer_machine(&st, &user, id, &req).await?))
}

/// Delete a machine and its disks. `confirm_name` must equal the machine's name.
/// Imported machines (ones Testlab didn't create) can't be deleted here.
#[utoipa::path(delete, path = "/api/machines/{id}", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = DeleteMachineRequest,
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError, description = "Name didn't match"),
        (status = 403, body = lab_core::ApiError, description = "Imported machine")))]
pub async fn delete_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<DeleteMachineRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = svc::delete_machine(&st, &user, id, &req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}
