//! Virtual thermal sensor presets, inspection, and live mutation endpoints.

use axum::extract::State;
use lab_core::{
    PatchThermalRequest, SetThermalRequest, ThermalConfig, ThermalOptions, ThermalStateResponse,
};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::services::machines::{audit, load_usable, load_visible};
use crate::state::AppState;

/// Built-in thermal sensor presets, bounds, and cluster capability availability.
#[utoipa::path(
    get,
    path = "/thermal-presets",
    tag = "machines",
    responses((status = 200, body = ThermalOptions))
)]
pub async fn presets(State(st): State<AppState>, _user: CurrentUser) -> ApiJson<ThermalOptions> {
    ApiJson(crate::thermal::options(&st))
}

/// Inspect a machine's virtual thermal sensor configuration and live readings.
#[utoipa::path(
    get,
    path = "/machines/{id}/thermal",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = ThermalStateResponse))
)]
pub async fn get_thermal(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<ThermalStateResponse>> {
    let m = load_visible(&st, &user, id).await?;
    let resp = crate::thermal::get(&st, &m).await?;
    Ok(ApiJson(resp))
}

/// Replace a machine's virtual thermal sensor configuration (enable/disable, preset, or full
/// sensor list). Attaching or detaching virtual BMC hardware requires the machine to be stopped;
/// once attached, sensor changes apply live without restarting the guest.
#[utoipa::path(
    put,
    path = "/machines/{id}/thermal",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = SetThermalRequest,
    responses((status = 200, body = ThermalStateResponse))
)]
pub async fn set_thermal(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<SetThermalRequest>,
) -> AppResult<ApiJson<ThermalStateResponse>> {
    let m = load_usable(&st, &user, id).await?;
    let current = m.thermal.clone().unwrap_or_else(ThermalConfig::disabled);
    let next = lab_core::thermal::resolve_set_request(&current, &req)?;
    let (_, resp) = crate::thermal::set(&st, &m, next.clone()).await?;
    if current != next {
        audit(
            &st,
            &user,
            "machine.thermal",
            &m,
            serde_json::json!({
                "before": current.summary(),
                "after": next.summary(),
                "thermal": next,
            }),
        )
        .await?;
    }
    Ok(ApiJson(resp))
}

/// Live-update one or more virtual thermal sensors (temperature, warning/critical thresholds,
/// or fault state) or switch to a built-in preset on a machine with thermal sensors enabled.
#[utoipa::path(
    patch,
    path = "/machines/{id}/thermal",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = PatchThermalRequest,
    responses((status = 200, body = ThermalStateResponse))
)]
pub async fn patch_thermal(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<PatchThermalRequest>,
) -> AppResult<ApiJson<ThermalStateResponse>> {
    let m = load_usable(&st, &user, id).await?;
    let before = m.thermal.clone().unwrap_or_else(ThermalConfig::disabled);
    let (_, resp) = crate::thermal::patch(&st, &m, &req).await?;
    if before != resp.config {
        audit(
            &st,
            &user,
            "machine.thermal",
            &m,
            serde_json::json!({
                "before": before.summary(),
                "after": resp.config.summary(),
                "thermal": resp.config,
            }),
        )
        .await?;
    }
    Ok(ApiJson(resp))
}
