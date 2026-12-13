//! Lifecycle endpoints: the host's expiry / idle auto-stop settings, and per-machine expiry
//! date and "Keep running". See [`crate::lifecycle`] for what labd does with them.

use axum::extract::State;
use lab_core::{
    KeepRunningRequest, LabError, LifecycleSettings, Machine, SetExpiryRequest,
    UpdateLifecycleRequest,
};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::events::Event;
use crate::lifecycle::{self, MAX_IDLE_HOURS};
use crate::reconciler::was_adopted;
use crate::services::machines::{audit, decorate_for_user, emit_machine, load_manageable};
use crate::state::AppState;

/// What labd does on its own with expired and idle machines. Everyone can read it.
#[utoipa::path(get, path = "/api/host/lifecycle", tag = "host",
    responses((status = 200, body = LifecycleSettings)))]
pub async fn get_lifecycle(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<LifecycleSettings>> {
    Ok(ApiJson(st.lifecycle.settings()))
}

/// Admins: switch automatic deletion of expired machines on or off, and set after how many
/// idle hours running machines are stopped (0 = never). Kept in the database; audited.
#[utoipa::path(patch, path = "/api/host/lifecycle", tag = "host",
    request_body = UpdateLifecycleRequest,
    responses((status = 200, body = LifecycleSettings), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn update_lifecycle(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<UpdateLifecycleRequest>,
) -> AppResult<ApiJson<LifecycleSettings>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    if let Some(h) = req.idle_stop_hours
        && h > MAX_IDLE_HOURS
    {
        return Err(LabError::invalid(
            format!("Idle stop can be at most {MAX_IDLE_HOURS} hours (30 days)"),
            Some("Enter a number of hours from 1 to 720, or 0 to never stop idle machines."),
        )
        .into());
    }
    let before = st.lifecycle.settings();
    let after = LifecycleSettings {
        expiry_enabled: req.expiry_enabled.unwrap_or(before.expiry_enabled),
        idle_stop_hours: req.idle_stop_hours.unwrap_or(before.idle_stop_hours),
        idle_action: req.idle_action.unwrap_or(before.idle_action),
    };
    if after != before {
        lifecycle::save_settings(&st, &after, &user.0.login).await?;
        db::audit(
            &st.db,
            Some(&user.0),
            "host.lifecycle",
            "host",
            None,
            user.audit_detail(serde_json::json!({
                "expiry_enabled": { "before": before.expiry_enabled, "after": after.expiry_enabled },
                "idle_stop_hours": { "before": before.idle_stop_hours, "after": after.idle_stop_hours },
                "idle_action": { "before": before.idle_action, "after": after.idle_action },
            })),
        )
        .await?;
        // Every running machine's idle countdown changed: clients refetch.
        st.events.send(Event::Resync);
    }
    Ok(ApiJson(after))
}

fn decorated(st: &AppState, user: &CurrentUser, mut m: Machine) -> ApiJson<Machine> {
    decorate_for_user(st, user, &mut m);
    ApiJson(m)
}

/// Owner or admin: when the machine deletes itself, as days from now (1-365), or `null` for
/// never. Only machines Testlab created can delete themselves. Audited (`machine.expiry`).
#[utoipa::path(put, path = "/api/machines/{id}/expiry", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = SetExpiryRequest,
    responses((status = 200, body = Machine), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn set_expiry(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<SetExpiryRequest>,
) -> AppResult<ApiJson<Machine>> {
    let m = load_manageable(&st, &user, id, "change when this machine deletes itself").await?;
    if was_adopted(&m) {
        return Err(LabError::forbidden(
            "Imported machines never delete themselves",
            Some("Delete it on the host with virt-manager or virsh when it's no longer needed."),
        )
        .into());
    }
    let at = match req.expires_in_days {
        None => None,
        Some(d @ 1..=365) => Some(db::now() + time::Duration::days(d.into())),
        Some(_) => {
            return Err(LabError::invalid(
                "Automatic deletion must be between 1 and 365 days away",
                Some("Pick a number of days from 1 to 365, or clear the date to keep it until someone deletes it."),
            )
            .into());
        }
    };
    db::set_machine_expiry(&st.db, id, at).await?;
    audit(
        &st,
        &user,
        "machine.expiry",
        &m,
        serde_json::json!({
            "before": m.expires_at.map(db::fmt_ts),
            "after": at.map(db::fmt_ts),
            "days": req.expires_in_days,
        }),
    )
    .await?;
    Ok(decorated(&st, &user, emit_machine(&st, id).await?))
}

/// Owner or admin: never stop this machine for being idle (for long-running tests), or
/// allow it again. Audited (`machine.keep_running`).
#[utoipa::path(put, path = "/api/machines/{id}/keep-running", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = KeepRunningRequest,
    responses((status = 200, body = Machine), (status = 403, body = lab_core::ApiError)))]
pub async fn set_keep_running(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<KeepRunningRequest>,
) -> AppResult<ApiJson<Machine>> {
    let m = load_manageable(&st, &user, id, "change whether this machine keeps running").await?;
    if m.keep_running != req.keep_running {
        db::set_keep_running(&st.db, id, req.keep_running).await?;
        audit(
            &st,
            &user,
            "machine.keep_running",
            &m,
            serde_json::json!({ "keep_running": req.keep_running }),
        )
        .await?;
    }
    Ok(decorated(&st, &user, emit_machine(&st, id).await?))
}
