//! Virtual ACPI battery and AC adapter emulation management on the controller (`labd`).
//!
//! Persists each machine's desired [`BatteryConfig`] in PostgreSQL and synchronizes it with the
//! compute node's [`lab_core::BatteryProvider`] (KVM virtual ACPI Control Method Battery & AC
//! Adapter):
//! * Changing charge level, AC online state, presence, charging/discharging rate, voltage, wear,
//!   or cycle count on a running machine with battery hardware attached takes effect immediately
//!   with zero restart.
//! * Enabling or disabling virtual battery hardware on a stopped machine attaches or detaches the
//!   virtual ACPI battery device in the domain definition cleanly.
//! * Before start and after create/clone/restore/revert/move/resize or worker reconnect,
//!   [`sync_machine`] and [`sync_node_machines`] re-push the persisted battery state so reboots,
//!   snapshots, and worker reconnects preserve battery state.

use lab_core::{
    BatteryConfig, BatteryOptions, BatteryStateResponse, LabError, LabResult, Machine,
    MachineHardwareConfig, MachineState, OsFamily, PatchBatteryRequest, SetBatteryRequest,
};
use uuid::Uuid;

use crate::db;
use crate::jobs::JobCtx;
use crate::services::machines::{emit_machine, node_for_machine};
use crate::state::AppState;

/// Presets, validation bounds, and cluster availability (`GET /api/battery-presets`).
#[must_use]
pub fn battery_options(st: &AppState) -> BatteryOptions {
    let available = st
        .nodes
        .list()
        .into_iter()
        .any(|h| h.is_online() && h.capabilities().battery_emulation);
    let reason = (!available).then(|| {
        "No online Linux KVM compute node with virtual battery emulation support is connected."
            .into()
    });
    BatteryOptions {
        presets: lab_core::battery::battery_presets(),
        limits: lab_core::battery::limits(),
        available,
        reason,
    }
}

/// Validate and resolve optional initial `CreateMachineRequest.battery` during machine admission.
pub fn resolve_initial_battery(
    os: OsFamily,
    req: Option<&SetBatteryRequest>,
) -> LabResult<Option<BatteryConfig>> {
    let Some(b) = req else {
        return Ok(None);
    };
    let resolved = lab_core::battery::resolve_set_request(&BatteryConfig::disabled(), b)
        .map_err(|e| e.on_field("battery"))?;
    if resolved.enabled && os == OsFamily::MacOs {
        return Err(LabError::unsupported(
            "Virtual battery emulation is only supported on Linux KVM machines",
        ));
    }
    Ok(resolved.enabled.then_some(resolved))
}

/// Check whether a machine can be managed for virtual battery emulation.
fn ensure_manageable(m: &Machine) -> LabResult<()> {
    if m.imported {
        return Err(LabError::forbidden(
            "Imported machines cannot attach Testlab virtual battery hardware",
            Some("Create a machine in Testlab to manage virtual battery hardware."),
        ));
    }
    if m.state == MachineState::Archived {
        return Err(LabError::conflict(
            format!("{} is archived", m.name),
            Some("Restore the machine before changing its battery configuration."),
        ));
    }
    if m.state == MachineState::Deleting {
        return Err(LabError::conflict(
            format!("{} is being deleted", m.name),
            None,
        ));
    }
    Ok(())
}

/// Inspect the machine's persisted battery config and whether virtual ACPI battery hardware is
/// currently attached on its compute node.
pub async fn get_battery(st: &AppState, m: &Machine) -> LabResult<BatteryStateResponse> {
    let config = m.battery.clone().unwrap_or_else(BatteryConfig::disabled);
    let hardware_attached = if m.imported || m.state == MachineState::Archived {
        false
    } else if let Ok(node) = node_for_machine(st, m).await
        && let Some(bp) = node.provider().as_battery()
    {
        match bp.battery_state(&m.backend_ref).await {
            Ok((attached, _)) => attached,
            Err(e) => {
                tracing::debug!(machine = %m.id, error = %e, "battery_state probe failed");
                config.enabled
            }
        }
    } else {
        false
    };
    Ok(BatteryStateResponse::from_config(
        m.id,
        config,
        hardware_attached,
    ))
}

/// Replace `m`'s battery configuration, applying it to the compute node and persisting to Postgres.
pub async fn set_battery(
    st: &AppState,
    m: &Machine,
    new_config: BatteryConfig,
) -> LabResult<(Machine, BatteryStateResponse)> {
    ensure_manageable(m)?;
    let normalized = lab_core::battery::normalize_config(&new_config)?;
    let node = node_for_machine(st, m).await?;
    let provider = node.provider();
    let battery = provider.require_battery()?;

    let attached = battery.apply_battery(&m.backend_ref, &normalized).await?;

    let persisted = normalized.enabled.then_some(&normalized);
    db::set_machine_battery(&st.db, m.id, persisted).await?;

    let mut next_hw = m.hardware.clone().unwrap_or_default();
    next_hw.battery = attached.then_some(true);
    let hw_opt = (next_hw != MachineHardwareConfig::default()).then_some(next_hw);
    db::set_machine_hardware(&st.db, m.id, hw_opt.as_ref()).await?;

    let updated = emit_machine(st, m.id).await?;

    let resp = BatteryStateResponse::from_config(m.id, normalized, attached);
    Ok((updated, resp))
}

/// Apply a partial live update (`PATCH /api/machines/{id}/battery`) onto `m`.
pub async fn patch_battery(
    st: &AppState,
    m: &Machine,
    req: &PatchBatteryRequest,
) -> LabResult<(Machine, BatteryStateResponse)> {
    ensure_manageable(m)?;
    let current = m.battery.clone().unwrap_or_else(BatteryConfig::disabled);
    let next = lab_core::battery::apply_patch(&current, req)?;
    set_battery(st, m, next).await
}

/// Best-effort sync of a machine's persisted battery config to its worker node (called after
/// create, start, restart, clone, snapshot revert, resize, move, or restore).
pub async fn sync_machine(st: &AppState, machine_id: Uuid, job: Option<&JobCtx>) {
    let Ok(Some(m)) = db::get_machine(&st.db, machine_id).await else {
        return;
    };
    let Some(cfg) = m.battery.as_ref() else {
        return;
    };
    if !cfg.enabled || m.imported || m.state == MachineState::Archived {
        return;
    }
    let Ok(node) = node_for_machine(st, &m).await else {
        return;
    };
    let provider = node.provider();
    let Some(bp) = provider.as_battery() else {
        return;
    };
    match bp.apply_battery(&m.backend_ref, cfg).await {
        Ok(_) => {
            if let Some(j) = job {
                let _ = j.log(format!("Virtual battery: {}", cfg.summary())).await;
            }
        }
        Err(e) => {
            tracing::warn!(
                machine = %m.id,
                error = %e,
                "failed to sync virtual battery state"
            );
            if let Some(j) = job {
                let _ = j
                    .log(format!("Virtual battery: failed to sync ({e})"))
                    .await;
            }
        }
    }
}

/// Best-effort sync of persisted battery configs for all eligible machines on `node_id` after
/// a compute node connects or reconnects.
pub async fn sync_node_machines(st: &AppState, node_id: &str) {
    let Some(handle) = st.nodes.get(node_id) else {
        return;
    };
    let Ok(provider) = handle.require_online_provider() else {
        return;
    };
    let Some(bp) = provider.as_battery() else {
        return;
    };
    let Ok(machines) = db::list_machines_on_node(&st.db, node_id).await else {
        return;
    };
    for m in machines {
        let Some(cfg) = m.battery.as_ref() else {
            continue;
        };
        if !cfg.enabled
            || m.imported
            || matches!(m.state, MachineState::Archived | MachineState::Deleting)
            || st.jobs.machine_busy(m.id)
        {
            continue;
        }
        if let Err(e) = bp.apply_battery(&m.backend_ref, cfg).await {
            tracing::warn!(
                node_id,
                machine = %m.id,
                error = %e,
                "failed to sync virtual battery state on node reconnect"
            );
        }
    }
}
