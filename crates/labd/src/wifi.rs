//! Physical USB Wi-Fi adapter passthrough management on the controller (`labd`).
//!
//! Discovers physical USB Wi-Fi dongles advertised by Linux KVM worker nodes, tracks exclusive
//! per-node leases in PostgreSQL (`idx_machines_node_wifi_adapter`), and coordinates live
//! hot-plug/hot-unplug and pre-boot `<hostdev>` synchronization over [`lab_core::WifiProvider`].

use std::collections::HashMap;

use lab_core::{
    AttachWifiRequest, HostWifiAdapter, LabError, LabResult, Machine, MachineState,
    MachineWifiAttachment, MachineWifiResponse, OsFamily, WifiAdapterStatus, WifiOptions,
};
use uuid::Uuid;

use crate::db;
use crate::jobs::JobCtx;
use crate::providers::NodeHandle;
use crate::services::machines::{emit_machine, node_for_machine};
use crate::state::AppState;

/// Fetch currently discovered USB Wi-Fi adapters for `handle` (from its live `NodeCapacity`
/// heartbeat, or directly from a local in-memory provider when no capacity snapshot is reported).
pub async fn discovered_adapters_for_node(handle: &NodeHandle) -> Vec<HostWifiAdapter> {
    if let Some(cap) = handle.capacity() {
        return cap.wifi_adapters;
    }
    if !handle.is_remote()
        && let Some(wp) = handle.provider().as_wifi()
    {
        return wp.list_wifi_adapters().await.unwrap_or_default();
    }
    Vec::new()
}

/// Build a lookup `(node_id, adapter_id) -> (machine_id, machine_name)` for all non-archived,
/// non-deleting machines that currently hold a USB Wi-Fi adapter lease.
fn leased_map(all_machines: &[db::MachineWithNode]) -> HashMap<(String, String), (Uuid, String)> {
    let mut map = HashMap::new();
    for mw in all_machines {
        if matches!(
            mw.machine.state,
            MachineState::Archived | MachineState::Deleting
        ) {
            continue;
        }
        if let Some(att) = mw.machine.wifi.as_ref() {
            map.insert(
                (mw.node_id.clone(), att.adapter_id.clone()),
                (mw.machine.id, mw.machine.name.clone()),
            );
        }
    }
    map
}

fn build_adapter_status(
    handle: &NodeHandle,
    adapter: HostWifiAdapter,
    leases: &HashMap<(String, String), (Uuid, String)>,
) -> WifiAdapterStatus {
    let node_online = handle.is_online();
    let holder = leases.get(&(handle.id.clone(), adapter.id.clone()));
    let available = node_online && holder.is_none();
    WifiAdapterStatus {
        node_id: handle.id.clone(),
        node_name: handle.display_name(),
        node_online,
        adapter,
        in_use_by_machine_id: holder.map(|(id, _)| *id),
        in_use_by_machine_name: holder.map(|(_, name)| name.clone()),
        available,
    }
}

/// Cluster-wide USB Wi-Fi adapter inventory (`GET /api/wifi-adapters`).
pub async fn wifi_options(st: &AppState) -> LabResult<WifiOptions> {
    let all_machines = db::list_machines_with_nodes(&st.db).await?;
    let leases = leased_map(&all_machines);

    let mut nodes = st.nodes.list();
    nodes.sort_by(|a, b| a.id.cmp(&b.id));

    let mut adapters = Vec::new();
    let mut any_capable_online = false;
    for handle in nodes {
        if handle.is_online() && handle.capabilities().wifi_passthrough {
            any_capable_online = true;
        }
        let host_adapters = discovered_adapters_for_node(&handle).await;
        for adapter in host_adapters {
            adapters.push(build_adapter_status(&handle, adapter, &leases));
        }
    }

    let total_count = adapters.len() as u32;
    let available_count = adapters.iter().filter(|a| a.available).count() as u32;
    let available = available_count > 0;
    let reason = if available {
        None
    } else if !any_capable_online {
        Some(
            "No online Linux KVM compute node with USB Wi-Fi passthrough support is connected."
                .into(),
        )
    } else if total_count == 0 {
        Some("No physical USB Wi-Fi adapter is detected on any online KVM compute node.".into())
    } else {
        Some(format!(
            "All {total_count} USB Wi-Fi adapter(s) are currently attached to other machines."
        ))
    };

    Ok(WifiOptions {
        adapters,
        available_count,
        total_count,
        available,
        reason,
    })
}

/// Return discovered USB Wi-Fi adapters and their lease statuses for a single compute node.
pub async fn node_wifi_adapters(
    st: &AppState,
    node_id: &str,
    live_override: Option<Vec<HostWifiAdapter>>,
) -> LabResult<Vec<WifiAdapterStatus>> {
    let Some(handle) = st.nodes.get(node_id) else {
        return Ok(Vec::new());
    };
    let all_machines = db::list_machines_with_nodes(&st.db).await?;
    let leases = leased_map(&all_machines);
    let host_adapters = match live_override {
        Some(list) => list,
        None => discovered_adapters_for_node(&handle).await,
    };
    Ok(host_adapters
        .into_iter()
        .map(|adapter| build_adapter_status(&handle, adapter, &leases))
        .collect())
}

/// Validate that a machine is eligible for USB Wi-Fi passthrough management.
fn ensure_manageable(m: &Machine) -> LabResult<()> {
    if m.imported {
        return Err(LabError::forbidden(
            "Imported machines cannot attach Testlab USB Wi-Fi passthrough adapters",
            Some("Create a machine in Testlab to manage USB Wi-Fi passthrough."),
        ));
    }
    if m.os == OsFamily::MacOs {
        return Err(LabError::unsupported(
            "USB Wi-Fi passthrough is only supported on Linux KVM machines",
        ));
    }
    if m.state == MachineState::Archived {
        return Err(LabError::conflict(
            format!("{} is archived", m.name),
            Some("Restore the machine before changing its USB Wi-Fi adapter."),
        ));
    }
    if m.state == MachineState::Deleting {
        return Err(LabError::conflict(
            format!("{} is being deleted", m.name),
            None,
        ));
    }
    if m.state == MachineState::Hibernated {
        return Err(LabError::conflict(
            format!("{} is hibernated", m.name),
            Some("Resume or stop the machine before attaching or detaching USB Wi-Fi."),
        ));
    }
    Ok(())
}

/// Validate optional `CreateMachineRequest.wifi` during machine admission.
pub fn resolve_initial_wifi(os: OsFamily, requested: Option<bool>) -> LabResult<bool> {
    let want = requested.unwrap_or(false);
    if want && os == OsFamily::MacOs {
        return Err(LabError::unsupported(
            "USB Wi-Fi passthrough is only supported on Linux KVM machines",
        ));
    }
    Ok(want)
}

/// Inspect a machine's USB Wi-Fi attachment and its compute node's USB Wi-Fi pool.
pub async fn get_wifi(st: &AppState, m: &Machine) -> LabResult<MachineWifiResponse> {
    let live_override = if !m.imported && m.state != MachineState::Archived {
        if let Ok(node) = node_for_machine(st, m).await
            && let Some(wp) = node.provider().as_wifi()
        {
            wp.list_wifi_adapters().await.ok()
        } else {
            None
        }
    } else {
        None
    };
    let node_adapters = node_wifi_adapters(st, &m.node_id, live_override).await?;
    Ok(MachineWifiResponse {
        machine_id: m.id,
        attached: m.wifi.is_some(),
        wifi: m.wifi.clone(),
        node_adapters,
    })
}

/// Attach a physical USB Wi-Fi adapter from `m`'s compute node (stopped or live hot-plug).
pub async fn attach_wifi(
    st: &AppState,
    m: &Machine,
    req: &AttachWifiRequest,
) -> LabResult<(Machine, MachineWifiResponse)> {
    ensure_manageable(m)?;
    let node = node_for_machine(st, m).await?;
    let provider = node.provider();
    let wp = provider.require_wifi()?;

    let live_adapters = wp.list_wifi_adapters().await?;
    if live_adapters.is_empty() {
        return Err(LabError::conflict(
            format!(
                "No physical USB Wi-Fi adapter is detected on node '{}'",
                node.display_name()
            ),
            Some("Plug a USB Wi-Fi dongle into this KVM compute node and try again."),
        ));
    }

    let all_machines = db::list_machines_with_nodes(&st.db).await?;
    let leases = leased_map(&all_machines);

    let chosen = if let Some(raw_id) = req.adapter_id.as_deref() {
        let port_id = lab_core::wifi::validate_usb_port_id(raw_id)?;
        let adapter = live_adapters
            .iter()
            .find(|a| a.id == port_id)
            .cloned()
            .ok_or_else(|| {
                LabError::not_found(format!(
                    "USB Wi-Fi adapter '{port_id}' on node '{}'",
                    node.display_name()
                ))
            })?;
        if let Some((holder_id, holder_name)) = leases.get(&(node.id.clone(), adapter.id.clone()))
            && *holder_id != m.id
        {
            return Err(LabError::conflict(
                format!(
                    "USB Wi-Fi adapter '{}' is already attached to '{}'",
                    adapter.label, holder_name
                ),
                Some("Detach it from that machine first, or choose another free adapter."),
            ));
        }
        adapter
    } else if let Some(existing) = m.wifi.as_ref()
        && let Some(same) = live_adapters.iter().find(|a| a.id == existing.adapter_id)
    {
        same.clone()
    } else {
        live_adapters
            .iter()
            .find(|a| {
                leases
                    .get(&(node.id.clone(), a.id.clone()))
                    .is_none_or(|(holder_id, _)| *holder_id == m.id)
            })
            .cloned()
            .ok_or_else(|| {
                LabError::conflict(
                    format!(
                        "All USB Wi-Fi adapters on node '{}' are currently attached to other machines",
                        node.display_name()
                    ),
                    Some("Detach Wi-Fi from another machine first, or plug in another USB Wi-Fi dongle."),
                )
            })?
    };

    let previous = m.wifi.clone();
    let tentative = MachineWifiAttachment {
        adapter_id: chosen.id.clone(),
        vendor_id: chosen.vendor_id.clone(),
        product_id: chosen.product_id.clone(),
        label: chosen.label.clone(),
        active: false,
    };

    // Atomically claim the lease in Postgres (guarded by idx_machines_node_wifi_adapter) BEFORE
    // issuing the remote hypervisor RPC so concurrent callers cannot double-book the dongle.
    db::set_machine_wifi(&st.db, m.id, Some(&tentative)).await?;

    let attached = match wp.attach_wifi(&m.backend_ref, &chosen.id, None, None).await {
        Ok(att) => att,
        Err(e) => {
            if let Err(rb_err) = db::set_machine_wifi(&st.db, m.id, previous.as_ref()).await {
                tracing::warn!(
                    machine = %m.id,
                    error = %rb_err,
                    "failed to roll back USB Wi-Fi lease after attach RPC error"
                );
            }
            return Err(e);
        }
    };

    db::set_machine_wifi(&st.db, m.id, Some(&attached)).await?;
    let updated = emit_machine(st, m.id).await?;
    let fresh_adapters = wp.list_wifi_adapters().await.ok().or(Some(live_adapters));
    let node_adapters = node_wifi_adapters(st, &updated.node_id, fresh_adapters).await?;
    let resp = MachineWifiResponse {
        machine_id: updated.id,
        attached: true,
        wifi: updated.wifi.clone(),
        node_adapters,
    };
    Ok((updated, resp))
}

/// Detach any physical USB Wi-Fi adapter from `m` (running hot-unplug or stopped) and release its
/// PostgreSQL lease.
pub async fn detach_wifi(st: &AppState, m: &Machine) -> LabResult<(Machine, MachineWifiResponse)> {
    ensure_manageable(m)?;
    let node = node_for_machine(st, m).await?;
    let provider = node.provider();
    let wp = provider.require_wifi()?;

    wp.detach_wifi(&m.backend_ref).await?;
    db::set_machine_wifi(&st.db, m.id, None).await?;

    let updated = emit_machine(st, m.id).await?;
    let fresh_adapters = wp.list_wifi_adapters().await.ok();
    let node_adapters = node_wifi_adapters(st, &updated.node_id, fresh_adapters).await?;
    let resp = MachineWifiResponse {
        machine_id: updated.id,
        attached: false,
        wifi: None,
        node_adapters,
    };
    Ok((updated, resp))
}

/// Ensure a machine's leased USB Wi-Fi adapter is attached with fresh `(bus, device)` numbers
/// before boot (called on create and before `start_machine`).
pub async fn sync_machine(st: &AppState, machine_id: Uuid, job: Option<&JobCtx>) {
    let Ok(Some(m)) = db::get_machine(&st.db, machine_id).await else {
        return;
    };
    let Some(att) = m.wifi.as_ref() else {
        return;
    };
    if m.imported || m.state == MachineState::Archived {
        return;
    }
    let Ok(node) = node_for_machine(st, &m).await else {
        return;
    };
    let provider = node.provider();
    let Some(wp) = provider.as_wifi() else {
        return;
    };
    match wp
        .attach_wifi(
            &m.backend_ref,
            &att.adapter_id,
            Some(&att.vendor_id),
            Some(&att.product_id),
        )
        .await
    {
        Ok(refreshed) => {
            if refreshed != *att {
                let _ = db::set_machine_wifi(&st.db, m.id, Some(&refreshed)).await;
                let _ = emit_machine(st, m.id).await;
            }
            if let Some(j) = job {
                let _ = j.log(format!("USB Wi-Fi: {}", refreshed.summary())).await;
            }
        }
        Err(e) => {
            tracing::warn!(
                machine = %m.id,
                adapter_id = %att.adapter_id,
                error = %e,
                "failed to sync USB Wi-Fi passthrough attachment"
            );
            if let Some(j) = job {
                let _ = j.log(format!("USB Wi-Fi: failed to attach ({e})")).await;
            }
        }
    }
}
