//! Network conditions (ADR-0005): store a machine's condition, turn it into a
//! [`NetworkPlan`] for its provider, and keep it applied.
//!
//! * Changing it (`PUT /api/machines/{id}/network`, [`set`]) applies it at once, running
//!   or not (a stopped machine keeps the link and filter settings in its definition).
//! * After every start, restart, revert, restore and create, the job calls
//!   [`after_boot`]: the host-side device (tap) is new, so shaping must be set again, and
//!   a snapshot or archive brings back the definition it was taken with.
//! * A background pass ([`spawn`]) applies it again whenever a running machine's tap
//!   changed since labd last applied it (started outside Testlab, libvirtd restarted,
//!   labd restarted).
//! * Isolated machines reach their group: the other isolated machines with the same group
//!   name, or with none, the owner's other isolated machines without a group. When a
//!   group's members change, the running members get the new list ([`refresh_group`]).
//!
//! Imported machines are never touched; other instances' machines never get here
//! (ADR-0003), and the libvirt provider refuses anything that isn't its own.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lab_core::{
    LabError, LabResult, Machine, MachineState, NetAvailability, NetworkCondition, NetworkMode,
    NetworkOptions, NetworkPlan, ProviderKind,
};
use uuid::Uuid;

use crate::db;
use crate::jobs::JobCtx;
use crate::services::machines::{emit_machine, node_for_machine};
use crate::state::AppState;

/// What labd last applied to a machine (memory only: after a restart of labd the
/// background pass applies every non-normal condition once more).
#[derive(Debug, Clone, PartialEq)]
struct Applied {
    tap: Option<String>,
    plan: NetworkPlan,
}

#[derive(Default)]
pub struct NetState {
    /// One apply at a time per machine.
    locks: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
    applied: Mutex<HashMap<Uuid, Applied>>,
}

impl NetState {
    fn lock_for(&self, id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        crate::lock_unpoison(&self.locks)
            .entry(id)
            .or_default()
            .clone()
    }

    fn forget(&self, id: Uuid) {
        crate::lock_unpoison(&self.applied).remove(&id);
        crate::lock_unpoison(&self.locks).remove(&id);
    }
}

/// The isolated group a machine belongs to (None unless it's isolated).
pub fn group_key(m: &Machine) -> Option<String> {
    let c = &m.network_condition;
    (c.mode == NetworkMode::Isolated).then(|| match &c.group {
        Some(g) => format!("group:{}", g.to_ascii_lowercase()),
        None => format!("owner:{}", m.owner_id),
    })
}

/// Machines labd may change the network of: its own, not archived, not imported.
fn manageable(m: &Machine) -> bool {
    !m.imported && m.state != MachineState::Archived
}

/// Does this labd have `CAP_NET_ADMIN` (or run as root)? Read from /proc/self/status.
fn has_net_admin() -> bool {
    const CAP_NET_ADMIN: u32 = 12;
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    status
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
        .is_some_and(|caps| caps & (1 << CAP_NET_ADMIN) != 0)
}

pub const SLOW_UNAVAILABLE: &str = "labd needs the CAP_NET_ADMIN capability for slow networks. \
     Admins: apply the current labd.service (re-run sudo deploy/install.sh).";

/// What the host can do (`GET /api/network-conditions`).
pub fn options(st: &AppState) -> NetworkOptions {
    let libvirt = st.nodes.has_provider(lab_core::ProviderKind::Libvirt);
    let none = |why: &str| NetAvailability {
        available: false,
        reason: Some(why.to_owned()),
    };
    let yes = NetAvailability {
        available: true,
        reason: None,
    };
    let no_backend = "No machine backend on this host supports network conditions.";
    // The fake provider (dev, tests) and a configured tc wrapper need no capability.
    let slow_ok = st.config.dev_fake_provider || st.config.tc_command != ["tc"] || has_net_admin();
    NetworkOptions {
        presets: lab_core::network::presets(),
        limits: lab_core::network::limits(),
        offline: if libvirt {
            yes.clone()
        } else {
            none(no_backend)
        },
        isolated: if libvirt {
            yes.clone()
        } else {
            none(no_backend)
        },
        slow: if !libvirt {
            none(no_backend)
        } else if slow_ok {
            yes
        } else {
            none(SLOW_UNAVAILABLE)
        },
    }
}

/// Check that this host and `provider` can apply `c` (already normalized).
pub fn check_available_for(
    st: &AppState,
    provider: ProviderKind,
    c: &NetworkCondition,
) -> LabResult<()> {
    if c.is_normal() {
        return Ok(());
    }
    if provider == ProviderKind::Tart {
        return Err(LabError::unsupported_with_hint(
            format!("{} networks on macOS (Tart) machines", c.label()),
            "Remote Mac node machines always use normal networking.",
        ));
    }
    check_available(st, c)
}

/// Check that this host can apply `c` (already normalized).
pub fn check_available(st: &AppState, c: &NetworkCondition) -> LabResult<()> {
    let o = options(st);
    let a = match c.mode {
        NetworkMode::Normal => return Ok(()),
        NetworkMode::Offline => o.offline,
        NetworkMode::Isolated => o.isolated,
        NetworkMode::Slow => o.slow,
    };
    if a.available {
        return Ok(());
    }
    Err(LabError::unsupported_with_hint(
        format!("{} networks on this host", c.label()),
        a.reason.as_deref().unwrap_or_default(),
    ))
}

/// The MAC addresses of `m`'s isolated group, its own included (sorted, so the plan is
/// the same whatever order the machines are listed in).
async fn peers(st: &AppState, m: &Machine) -> LabResult<Vec<String>> {
    let key = group_key(m);
    let node = node_for_machine(st, m).await?;
    let node_id = node.id.clone();
    let provider = node.provider();
    let mut macs = Vec::new();
    for mw in db::list_machines_with_nodes(&st.db).await? {
        let other = mw.machine;
        if other.id != m.id
            && (!manageable(&other) || mw.node_id != node_id || group_key(&other) != key)
        {
            continue;
        }
        match provider.nic(&other.backend_ref).await {
            Ok(n) => macs.extend(n.mac),
            // A member whose VM isn't there (yet): it gets the list when it starts.
            Err(e) => {
                tracing::debug!(machine = %other.name, error = %e, "no MAC for an isolated peer");
            }
        }
    }
    macs.sort();
    macs.dedup();
    if macs.is_empty() {
        return Err(LabError::backend(
            format!("couldn't read the network card of {}", m.name),
            None,
        ));
    }
    Ok(macs)
}

/// The plan for `m`'s condition.
pub async fn plan_for(st: &AppState, m: &Machine) -> LabResult<NetworkPlan> {
    let c = &m.network_condition;
    Ok(match c.mode {
        NetworkMode::Normal => NetworkPlan::normal(),
        NetworkMode::Offline => NetworkPlan {
            link_up: false,
            ..NetworkPlan::normal()
        },
        NetworkMode::Slow => NetworkPlan {
            shaping: c.shaping.clone(),
            ..NetworkPlan::normal()
        },
        NetworkMode::Isolated => NetworkPlan {
            isolate_peers: Some(peers(st, m).await?),
            ..NetworkPlan::normal()
        },
    })
}

/// Apply `m`'s stored condition now. Records (and broadcasts) the outcome in
/// `network_error`. Imported and archived machines are left alone.
pub async fn apply(st: &AppState, id: Uuid) -> LabResult<()> {
    let lock = st.net.lock_for(id);
    let _held = lock.lock().await;
    let Some(m) = db::get_machine(&st.db, id).await? else {
        st.net.forget(id);
        return Ok(());
    };
    if !manageable(&m) {
        return Ok(());
    }
    let provider = node_for_machine(st, &m).await?.provider();
    let result = async {
        let plan = plan_for(st, &m).await?;
        let nic = provider.apply_network(&m.backend_ref, &plan).await?;
        Ok::<_, LabError>((plan, nic))
    }
    .await;
    let error = match &result {
        Ok((plan, nic)) => {
            crate::lock_unpoison(&st.net.applied).insert(
                id,
                Applied {
                    tap: nic.tap.clone(),
                    plan: plan.clone(),
                },
            );
            None
        }
        Err(e) => {
            crate::lock_unpoison(&st.net.applied).remove(&id);
            Some(match e.hint() {
                Some(h) => format!("{e}. {h}"),
                None => e.to_string(),
            })
        }
    };
    if db::set_network_error(&st.db, id, error.as_deref()).await? {
        let _ = emit_machine(st, id).await;
    }
    result.map(|_| ())
}

/// Apply the condition again after the machine (re)booted, went back to a snapshot or was
/// restored. A failure is logged (in the job's log when there is one), never fatal: the
/// machine itself is fine, and its page shows the problem.
///
/// `definition_may_differ`: the machine's definition may not match its condition (it went
/// back to a snapshot or was restored from an archive), so a normal condition is applied
/// too. Otherwise a normal machine is left as it is (nothing was set on it).
pub async fn after_boot(
    st: &AppState,
    id: Uuid,
    ctx: Option<&JobCtx>,
    definition_may_differ: bool,
) {
    let Ok(Some(m)) = db::get_machine(&st.db, id).await else {
        return;
    };
    if !manageable(&m) {
        return;
    }
    let normal = m.network_condition.is_normal();
    if normal && !definition_may_differ {
        crate::lock_unpoison(&st.net.applied).remove(&id);
        return;
    }
    match apply(st, id).await {
        Ok(()) if !normal => {
            if let Some(ctx) = ctx {
                let _ = ctx
                    .log(format!("Network: {}", m.network_condition.label()))
                    .await;
            }
        }
        Ok(()) => {}
        Err(e) => {
            tracing::warn!(machine = %m.name, error = %e, "couldn't apply the network condition");
            if let Some(ctx) = ctx {
                let _ = ctx
                    .log(format!(
                        "Couldn't set the network to {}: {e}",
                        m.network_condition.label()
                    ))
                    .await;
            }
        }
    }
}

/// Give the running members of isolated group `key` the current member list (a machine
/// joined, left or was deleted). `except`: a machine that already has it.
pub async fn refresh_group(st: &AppState, key: &str, except: Option<Uuid>) {
    let Ok(all) = db::list_machines(&st.db).await else {
        return;
    };
    for m in all {
        if Some(m.id) == except
            || m.state != MachineState::Running
            || !manageable(&m)
            || group_key(&m).as_deref() != Some(key)
        {
            continue;
        }
        if let Err(e) = apply(st, m.id).await {
            tracing::warn!(machine = %m.name, error = %e, "couldn't update an isolated group member");
        }
    }
}

/// A machine is gone (deleted): forget it, and tell its isolated group.
pub async fn forget(st: &AppState, m: &Machine) {
    st.net.forget(m.id);
    if let Some(key) = group_key(m) {
        refresh_group(st, &key, None).await;
    }
}

/// Change `m`'s condition to `new` (normalized and checked): store it, apply it, and
/// update the isolated groups it left or joined. If it can't be applied, the old one is
/// put back and the error returned.
pub async fn set(st: &AppState, m: &Machine, new: NetworkCondition) -> LabResult<Machine> {
    check_available_for(st, m.provider, &new)?;
    let old = m.network_condition.clone();
    db::set_network_condition(&st.db, m.id, &new).await?;
    let mut updated = m.clone();
    updated.network_condition = new.clone();
    // A machine still being created gets it at the end of its create job.
    if m.state != MachineState::Creating
        && let Err(e) = apply(st, m.id).await
    {
        db::set_network_condition(&st.db, m.id, &old).await?;
        let _ = apply(st, m.id).await;
        let _ = db::set_network_error(&st.db, m.id, None).await;
        let _ = emit_machine(st, m.id).await;
        return Err(e);
    }
    let (was, now) = (group_key(m), group_key(&updated));
    if was != now {
        for key in [was, now].into_iter().flatten() {
            refresh_group(st, &key, Some(m.id)).await;
        }
    }
    emit_machine(st, m.id).await
}

/// The background pass: apply a running machine's condition again when its host-side
/// device changed since labd last applied it (or labd never did, e.g. after a restart).
pub async fn reapply_drifted(st: &AppState) -> LabResult<usize> {
    let mut n = 0;
    for m in db::list_machines(&st.db).await? {
        if m.network_condition.is_normal()
            || m.state != MachineState::Running
            || !manageable(&m)
            || st.jobs.machine_busy(m.id)
        {
            continue;
        }
        let Ok(node) = node_for_machine(st, &m).await else {
            continue;
        };
        let provider = node.provider();
        let Ok(nic) = provider.nic(&m.backend_ref).await else {
            continue;
        };
        let last = crate::lock_unpoison(&st.net.applied).get(&m.id).cloned();
        if last.is_some_and(|a| a.tap == nic.tap && nic.tap.is_some()) {
            continue;
        }
        tracing::info!(machine = %m.name, tap = ?nic.tap, "applying the network condition again");
        if apply(st, m.id).await.is_ok() {
            n += 1;
        }
    }
    Ok(n)
}

/// Run [`reapply_drifted`] every `reconcile_interval_secs` until shutdown.
pub fn spawn(st: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let every = Duration::from_secs(st.config.reconcile_interval_secs.max(1));
        loop {
            if let Err(e) = reapply_drifted(&st).await {
                tracing::debug!(error = %e, "network condition pass failed");
            }
            tokio::select! {
                () = tokio::time::sleep(every) => {}
                () = st.shutdown.cancelled() => break,
            }
        }
    })
}
