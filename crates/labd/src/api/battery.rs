//! Virtual ACPI battery presets, inspection, and live mutation endpoints.

use axum::extract::State;
use lab_core::{
    BatteryConfig, BatteryOptions, BatteryStateResponse, PatchBatteryRequest, SetBatteryRequest,
};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::services::machines::{audit, load_usable, load_visible};
use crate::state::AppState;

/// Built-in virtual battery presets, bounds, and cluster capability availability.
#[utoipa::path(
    get,
    path = "/battery-presets",
    tag = "machines",
    responses((status = 200, body = BatteryOptions))
)]
pub async fn presets(State(st): State<AppState>, _user: CurrentUser) -> ApiJson<BatteryOptions> {
    ApiJson(crate::battery::battery_options(&st))
}

/// Inspect a machine's virtual battery configuration, derived health/remaining capacity, and
/// live hardware attachment status.
#[utoipa::path(
    get,
    path = "/machines/{id}/battery",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = BatteryStateResponse))
)]
pub async fn get_battery(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<BatteryStateResponse>> {
    let m = load_visible(&st, &user, id).await?;
    let resp = crate::battery::get_battery(&st, &m).await?;
    Ok(ApiJson(resp))
}

/// Replace a machine's virtual battery configuration (enable/disable, preset, or explicit fields).
/// Attaching or detaching virtual ACPI battery hardware requires the machine to be stopped; once
/// attached, battery state changes apply live without restarting the guest.
#[utoipa::path(
    put,
    path = "/machines/{id}/battery",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = SetBatteryRequest,
    responses((status = 200, body = BatteryStateResponse))
)]
pub async fn set_battery(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<SetBatteryRequest>,
) -> AppResult<ApiJson<BatteryStateResponse>> {
    let m = load_usable(&st, &user, id).await?;
    let current = m.battery.clone().unwrap_or_else(BatteryConfig::disabled);
    let next = lab_core::battery::resolve_set_request(&current, &req)?;
    let (_, resp) = crate::battery::set_battery(&st, &m, next).await?;
    if current != resp.config {
        audit(
            &st,
            &user,
            "machine.battery_set",
            &m,
            serde_json::json!({
                "before": current.summary(),
                "after": resp.config.summary(),
                "enabled": resp.config.enabled,
                "battery": resp.config,
            }),
        )
        .await?;
    }
    Ok(ApiJson(resp))
}

/// Live-update virtual battery charge, AC power, presence, wear/health, cycles, voltage, or
/// switch to a built-in preset on a machine with battery emulation enabled.
#[utoipa::path(
    patch,
    path = "/machines/{id}/battery",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = PatchBatteryRequest,
    responses((status = 200, body = BatteryStateResponse))
)]
pub async fn patch_battery(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<PatchBatteryRequest>,
) -> AppResult<ApiJson<BatteryStateResponse>> {
    let m = load_usable(&st, &user, id).await?;
    let before = m.battery.clone().unwrap_or_else(BatteryConfig::disabled);
    let (_, resp) = crate::battery::patch_battery(&st, &m, &req).await?;
    if before != resp.config {
        audit(
            &st,
            &user,
            "machine.battery_patch",
            &m,
            serde_json::json!({
                "before": before.summary(),
                "after": resp.config.summary(),
                "enabled": resp.config.enabled,
                "battery": resp.config,
            }),
        )
        .await?;
    }
    Ok(ApiJson(resp))
}
