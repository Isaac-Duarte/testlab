//! Network conditions (WP-15): what the host offers, and changing a machine's condition.

use axum::extract::State;
use lab_core::{LabError, Machine, MachineState, NetworkCondition, NetworkOptions};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::services::machines::{audit, load_usable};
use crate::state::AppState;

/// Presets, bounds of custom values, and which conditions this host can apply.
#[utoipa::path(get, path = "/api/network-conditions", tag = "machines",
    responses((status = 200, body = NetworkOptions)))]
pub async fn options(State(st): State<AppState>, _user: CurrentUser) -> ApiJson<NetworkOptions> {
    ApiJson(crate::netcond::options(&st))
}

/// Change a machine's network condition: normal, offline (cable unplugged), isolated
/// (reaches its group only) or slow (latency, loss, bandwidth). Takes effect at once, no
/// restart; a stopped machine gets it when it starts. Anyone who can use the machine.
#[utoipa::path(put, path = "/api/machines/{id}/network", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = NetworkCondition,
    responses(
        (status = 200, body = Machine),
        (status = 400, body = lab_core::ApiError, description = "Invalid values"),
        (status = 403, body = lab_core::ApiError, description = "Not yours, not shared, or imported"),
        (status = 409, body = lab_core::ApiError, description = "Being deleted"),
        (status = 422, body = lab_core::ApiError, description = "This host can't apply it (e.g. slow without CAP_NET_ADMIN)"),
    ))]
pub async fn set_network(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<NetworkCondition>,
) -> AppResult<ApiJson<Machine>> {
    let m = load_usable(&st, &user, id).await?;
    if m.imported {
        return Err(LabError::forbidden(
            "Imported machines keep their own network",
            Some("Change it on the host with virt-manager or virsh."),
        )
        .into());
    }
    if m.state == MachineState::Deleting {
        return Err(LabError::conflict(format!("{} is being deleted", m.name), None).into());
    }
    let new = lab_core::network::normalize(&req)?;
    crate::netcond::check_available(&st, &new)?;
    let before = m.network_condition.clone();
    let mut updated = crate::netcond::set(&st, &m, new.clone()).await?;
    if before != new {
        audit(
            &st,
            &user,
            "machine.network",
            &m,
            serde_json::json!({
                "before": before.label(),
                "after": new.label(),
                "condition": new,
            }),
        )
        .await?;
    }
    crate::lifecycle::decorate(&st, &mut updated);
    Ok(ApiJson(updated))
}
