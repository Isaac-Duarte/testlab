//! Physical USB Wi-Fi passthrough inventory, inspection, attach, and detach endpoints.

use axum::extract::State;
use lab_core::{AttachWifiRequest, MachineWifiResponse, WifiOptions};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::services::machines::{audit, load_usable, load_visible};
use crate::state::AppState;

/// Cluster-wide physical USB Wi-Fi adapters and availability (`GET /api/wifi-adapters`).
#[utoipa::path(
    get,
    path = "/wifi-adapters",
    tag = "machines",
    responses((status = 200, body = WifiOptions))
)]
pub async fn adapters(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<WifiOptions>> {
    Ok(ApiJson(crate::wifi::wifi_options(&st, &user).await?))
}

/// Inspect a machine's USB Wi-Fi attachment and the USB Wi-Fi adapter pool on its compute node.
#[utoipa::path(
    get,
    path = "/machines/{id}/wifi",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = MachineWifiResponse))
)]
pub async fn get_wifi(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<MachineWifiResponse>> {
    let m = load_visible(&st, &user, id).await?;
    let resp = crate::wifi::get_wifi(&st, &user, &m).await?;
    Ok(ApiJson(resp))
}

/// Attach a physical USB Wi-Fi adapter from the machine's KVM compute node (stopped or running
/// hot-plug). Omit `adapter_id` to claim the first free adapter on that node.
#[utoipa::path(
    put,
    path = "/machines/{id}/wifi",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = AttachWifiRequest,
    responses((status = 200, body = MachineWifiResponse))
)]
pub async fn attach_wifi(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<AttachWifiRequest>,
) -> AppResult<ApiJson<MachineWifiResponse>> {
    let m = load_usable(&st, &user, id).await?;
    let before = m.wifi.clone();
    let (_, resp) = crate::wifi::attach_wifi(&st, &user, &m, &req).await?;
    if before != resp.wifi {
        audit(
            &st,
            &user,
            "machine.wifi_attach",
            &m,
            serde_json::json!({
                "before": before.as_ref().map(lab_core::MachineWifiAttachment::summary),
                "after": resp.wifi.as_ref().map(lab_core::MachineWifiAttachment::summary),
                "wifi": resp.wifi,
            }),
        )
        .await?;
    }
    Ok(ApiJson(resp))
}

/// Detach any physical USB Wi-Fi adapter from the machine (running hot-unplug or stopped) and
/// return the dongle to the compute node's free pool.
#[utoipa::path(
    delete,
    path = "/machines/{id}/wifi",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = MachineWifiResponse))
)]
pub async fn detach_wifi(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<MachineWifiResponse>> {
    let m = load_usable(&st, &user, id).await?;
    let before = m.wifi.clone();
    let (_, resp) = crate::wifi::detach_wifi(&st, &user, &m).await?;
    if before.is_some() {
        audit(
            &st,
            &user,
            "machine.wifi_detach",
            &m,
            serde_json::json!({
                "before": before.as_ref().map(lab_core::MachineWifiAttachment::summary),
                "wifi": serde_json::Value::Null,
            }),
        )
        .await?;
    }
    Ok(ApiJson(resp))
}
