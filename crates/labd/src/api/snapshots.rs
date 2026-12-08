//! Snapshots of a machine. Taking and reverting run as jobs; listing and deleting are direct.

use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{Job, JobKind, LabError, LabResult, MachineState, Snapshot};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::machines::{emit_machine, load_actionable, load_visible, provider_for};
use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::state::AppState;

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CreateSnapshotRequest {
    /// Letters, digits, `.`, `_`, `-` (max 64), e.g. "before-agent-install".
    pub name: String,
    #[serde(default)]
    pub description: String,
}

fn validate_snapshot_name(name: &str) -> LabResult<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err(LabError::invalid(
            format!("\"{name}\" isn't a valid snapshot name"),
            Some("Use up to 64 letters, numbers, dots, dashes or underscores, e.g. before-update."),
        ));
    }
    Ok(())
}

async fn audit(
    st: &AppState,
    user: &CurrentUser,
    action: &str,
    machine_id: Uuid,
    name: &str,
) -> LabResult<()> {
    db::audit(
        &st.db,
        Some(&user.0),
        action,
        "machine",
        Some(machine_id.to_string()),
        serde_json::json!({ "snapshot": name }),
    )
    .await
}

#[utoipa::path(get, path = "/api/machines/{id}/snapshots", tag = "snapshots",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = Vec<Snapshot>)))]
pub async fn list_snapshots(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Vec<Snapshot>>> {
    let rec = load_visible(&st, &user, id).await?;
    let provider = provider_for(&st, &rec.machine.provider)?;
    Ok(ApiJson(provider.snapshots(&rec.machine.backend_ref).await?))
}

#[utoipa::path(post, path = "/api/machines/{id}/snapshots", tag = "snapshots",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = CreateSnapshotRequest,
    responses((status = 202, body = Job)))]
pub async fn create_snapshot(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<CreateSnapshotRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    validate_snapshot_name(&req.name)?;
    let rec = load_actionable(&st, &user, id).await?;
    let m = rec.machine;
    if matches!(m.state, MachineState::Creating | MachineState::Deleting) {
        return Err(LabError::invalid(
            "This machine is still being set up or removed",
            Some("Wait for that to finish first."),
        )
        .into());
    }
    let provider = provider_for(&st, &m.provider)?;
    let (name, desc, backend_ref) = (
        req.name.clone(),
        req.description.clone(),
        m.backend_ref.clone(),
    );
    let job = st
        .jobs
        .submit(
            JobKind::Snapshot,
            Some(id),
            user.0.id,
            format!("Waiting to snapshot {}", m.name),
            move |ctx| async move {
                ctx.update(format!("Taking snapshot \"{name}\""), Some(0.2))
                    .await?;
                provider.snapshot(&backend_ref, &name, &desc).await?;
                ctx.update(format!("Snapshot \"{name}\" taken"), Some(1.0))
                    .await
            },
        )
        .await?;
    audit(&st, &user, "snapshot.create", id, &req.name).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Roll the machine back to a snapshot (everything since is lost).
#[utoipa::path(post, path = "/api/machines/{id}/snapshots/{name}/revert", tag = "snapshots",
    params(("id" = Uuid, Path, description = "Machine id"), ("name" = String, Path, description = "Snapshot name")),
    responses((status = 202, body = Job)))]
pub async fn revert_snapshot(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, name)): ApiPath<(Uuid, String)>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    validate_snapshot_name(&name)?;
    let rec = load_actionable(&st, &user, id).await?;
    let m = rec.machine;
    let provider = provider_for(&st, &m.provider)?;
    let (st2, snap, backend_ref) = (st.clone(), name.clone(), m.backend_ref.clone());
    let job = st
        .jobs
        .submit(
            JobKind::Revert,
            Some(id),
            user.0.id,
            format!("Waiting to revert {}", m.name),
            move |ctx| async move {
                ctx.update(format!("Reverting to \"{snap}\""), Some(0.2))
                    .await?;
                provider.revert(&backend_ref, &snap).await?;
                // Reverting can change power state (snapshots of running machines resume running).
                if let Ok(state) = provider.state(&backend_ref).await {
                    let ip = provider.ip_address(&backend_ref).await.ok().flatten();
                    db::set_machine_state(&st2.db, id, &state, ip.as_deref()).await?;
                    emit_machine(&st2, id).await?;
                }
                ctx.update(format!("Reverted to \"{snap}\""), Some(1.0))
                    .await
            },
        )
        .await?;
    audit(&st, &user, "snapshot.revert", id, &name).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

#[utoipa::path(delete, path = "/api/machines/{id}/snapshots/{name}", tag = "snapshots",
    params(("id" = Uuid, Path, description = "Machine id"), ("name" = String, Path, description = "Snapshot name")),
    responses((status = 204, description = "Deleted"), (status = 404, body = lab_core::ApiError)))]
pub async fn delete_snapshot(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, name)): ApiPath<(Uuid, String)>,
) -> AppResult<StatusCode> {
    validate_snapshot_name(&name)?;
    let rec = load_actionable(&st, &user, id).await?;
    st.jobs.ensure_idle(id)?;
    let provider = provider_for(&st, &rec.machine.provider)?;
    audit(&st, &user, "snapshot.delete", id, &name).await?;
    provider
        .delete_snapshot(&rec.machine.backend_ref, &name)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
