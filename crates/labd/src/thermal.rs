//! Virtual thermal sensor management on the controller (`labd`).
//!
//! Persists each machine's desired [`ThermalConfig`] in PostgreSQL and synchronizes it with the
//! compute node's [`lab_core::ThermalProvider`] (KVM embedded IPMI 2.0 BMC):
//! * Changing temperatures, thresholds, or faults on a running machine with thermal hardware
//!   attached takes effect immediately with zero restart.
//! * Enabling or disabling thermal hardware on a stopped machine attaches or detaches the
//!   virtual IPMI BMC in the domain definition cleanly.
//! * Before start and after create/clone/restore/revert, [`sync_machine`] re-pushes the
//!   persisted sensor state so reboots, snapshots, and worker reconnects preserve readings.

use lab_core::{
    LabError, LabResult, Machine, MachineHardwareConfig, MachineState, PatchThermalRequest,
    ThermalConfig, ThermalOptions, ThermalStateResponse,
};
use uuid::Uuid;

use crate::db;
use crate::jobs::JobCtx;
use crate::services::machines::{emit_machine, node_for_machine};
use crate::state::AppState;

/// Presets, validation bounds, and cluster availability (`GET /api/thermal-presets`).
#[must_use]
pub fn options(st: &AppState) -> ThermalOptions {
    let available = st
        .nodes
        .list()
        .into_iter()
        .any(|h| h.is_online() && h.capabilities().thermal_sensors);
    let reason = (!available).then(|| {
        "No online Linux KVM compute node with virtual thermal sensor support is connected.".into()
    });
    ThermalOptions {
        presets: lab_core::thermal::presets(),
        limits: lab_core::thermal::limits(),
        available,
        reason,
    }
}

/// Check whether a machine can be managed for virtual thermal sensors.
fn ensure_manageable(m: &Machine) -> LabResult<()> {
    if m.imported {
        return Err(LabError::forbidden(
            "Imported machines cannot attach Testlab virtual thermal sensors",
            Some("Create a machine in Testlab to manage virtual thermal hardware."),
        ));
    }
    if m.state == MachineState::Archived {
        return Err(LabError::conflict(
            format!("{} is archived", m.name),
            Some("Restore the machine before changing its thermal sensors."),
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

/// Inspect the machine's persisted thermal config and whether virtual BMC hardware is currently
/// attached on its compute node.
pub async fn get(st: &AppState, m: &Machine) -> LabResult<ThermalStateResponse> {
    let config = m.thermal.clone().unwrap_or_else(ThermalConfig::disabled);
    let hardware_attached = if m.imported || m.state == MachineState::Archived {
        false
    } else if let Ok(node) = node_for_machine(st, m).await
        && let Some(tp) = node.provider().as_thermal()
    {
        match tp.thermal_state(&m.backend_ref).await {
            Ok((attached, _)) => attached,
            Err(e) => {
                tracing::debug!(machine = %m.id, error = %e, "thermal_state probe failed");
                config.enabled
            }
        }
    } else {
        false
    };
    Ok(ThermalStateResponse {
        machine_id: m.id,
        config,
        hardware_attached,
    })
}

/// Replace `m`'s thermal configuration, applying it to the compute node and persisting to Postgres.
pub async fn set(
    st: &AppState,
    m: &Machine,
    new_config: ThermalConfig,
) -> LabResult<(Machine, ThermalStateResponse)> {
    ensure_manageable(m)?;
    let normalized = lab_core::thermal::normalize_config(&new_config)?;
    let node = node_for_machine(st, m).await?;
    let provider = node.provider();
    let thermal = provider.require_thermal()?;

    let attached = thermal.apply_thermal(&m.backend_ref, &normalized).await?;

    let persisted = normalized.enabled.then_some(&normalized);
    db::set_thermal_config(&st.db, m.id, persisted).await?;

    let mut next_hw = m.hardware.clone().unwrap_or_default();
    next_hw.thermal_sensors = attached.then_some(true);
    let hw_opt = (next_hw != MachineHardwareConfig::default()).then_some(next_hw);
    db::set_machine_hardware(&st.db, m.id, hw_opt.as_ref()).await?;

    let updated = emit_machine(st, m.id).await?;

    let resp = ThermalStateResponse {
        machine_id: m.id,
        config: normalized,
        hardware_attached: attached,
    };
    Ok((updated, resp))
}

/// Apply a partial live update (`PATCH /api/machines/{id}/thermal`) onto `m`.
pub async fn patch(
    st: &AppState,
    m: &Machine,
    req: &PatchThermalRequest,
) -> LabResult<(Machine, ThermalStateResponse)> {
    ensure_manageable(m)?;
    let current = m.thermal.clone().unwrap_or_else(ThermalConfig::disabled);
    let next = lab_core::thermal::apply_patch(&current, req)?;
    set(st, m, next).await
}

/// Best-effort sync of a machine's persisted thermal config to its worker node (called after
/// create, start, restart, clone, snapshot revert, or restore).
pub async fn sync_machine(st: &AppState, machine_id: Uuid, job: Option<&JobCtx>) {
    let Ok(Some(m)) = db::get_machine(&st.db, machine_id).await else {
        return;
    };
    let Some(cfg) = m.thermal.as_ref() else {
        return;
    };
    if !cfg.enabled || m.imported || m.state == MachineState::Archived {
        return;
    }
    let Ok(node) = node_for_machine(st, &m).await else {
        return;
    };
    let provider = node.provider();
    let Some(tp) = provider.as_thermal() else {
        return;
    };
    match tp.apply_thermal(&m.backend_ref, cfg).await {
        Ok(_) => {
            if let Some(j) = job {
                let _ = j.log(format!("Thermal sensors: {}", cfg.summary())).await;
            }
        }
        Err(e) => {
            tracing::warn!(
                machine = %m.id,
                error = %e,
                "failed to sync virtual thermal sensors"
            );
            if let Some(j) = job {
                let _ = j
                    .log(format!("Thermal sensors: failed to sync ({e})"))
                    .await;
            }
        }
    }
}
