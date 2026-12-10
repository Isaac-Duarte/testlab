//! Keeps the `machines` table in step with what the backends actually have.
//!
//! READ-ONLY towards backends: it only ever calls `list()`, `ip_address()` and, for legacy
//! machines of its own, `claim()` (which only adds this labd's instance id to the machine's
//! metadata). It updates state/IP (and best-effort disk usage) of known machines and imports
//! unknown backend machines (owned by the first admin). It never starts, stops, creates or
//! deletes anything on a backend.
//!
//! ## Several labds on one host
//!
//! Providers never list another labd instance's machines. What they do list is handled by
//! [`Ownership`]:
//!
//! * **Ours** (carries this labd's instance id): updated, or re-adopted if the database lost
//!   it.
//! * **Legacy** (made by a Testlab from before instance ids): claimed (stamped with our
//!   instance id) only if the database has a row for it that labd *created* (not one the
//!   reconciler adopted: earlier labds adopted other instances' machines by mistake).
//!   Otherwise it is another instance's machine and is ignored like one.
//! * **Unmanaged** (pre-existing VMs): imported read-only if `import_existing_vms` is on.
//!
//! Rows the reconciler adopted (imported or re-adopted, see [`was_adopted`]) whose machine
//! is gone from the backend, or now belongs to someone else, are removed ("forgotten"):
//! labd never had anything of its own in them. Rows labd created itself are kept and marked
//! `unknown` instead, as before.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    DiscoveredMachine, LabResult, Machine, MachineState, OsFamily, Ownership, Provider,
    ProviderKind,
};
use uuid::Uuid;

use crate::db;
use crate::error::{BusyBackoff, is_db_busy};
use crate::events::Event;
use crate::state::AppState;

pub const IMPORT_NOTE: &str = "Imported from existing VM";
pub const READOPT_NOTE: &str =
    "Testlab machine found on the backend but missing from labd's database";

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Report {
    pub updated: usize,
    pub imported: usize,
    pub missing: usize,
    /// Legacy machines stamped with this labd's instance id.
    pub claimed: usize,
    /// Adopted rows removed because their machine is gone or another instance's.
    pub forgotten: usize,
}

/// `os_variant` of every row the reconciler creates.
pub const IMPORTED_VARIANT: &str = "imported";

/// A row the reconciler adopted from the backend (a pre-existing VM, or a Testlab machine
/// the database didn't have) rather than one labd created.
pub fn was_adopted(m: &Machine) -> bool {
    m.imported || m.os_variant == IMPORTED_VARIANT
}

/// Run forever: every `reconcile_interval_secs`, and whenever someone pokes `state.reconcile`.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let every = Duration::from_secs(state.config.reconcile_interval_secs);
        let mut backoff = BusyBackoff::new("reconcile", every, Duration::from_secs(300));
        loop {
            // A job that nothing works on any more mustn't keep its machine busy.
            state.jobs.reap_orphans().await;
            let wait = match reconcile_once(&state).await {
                Err(e) if is_db_busy(&e) => backoff.busy(&e),
                Err(e) => {
                    tracing::warn!(error = %e, "reconcile failed");
                    backoff.ok()
                }
                Ok(r) => {
                    if r != Report::default() {
                        tracing::info!(?r, "reconciled");
                    }
                    backoff.ok()
                }
            };
            // While backing off, a finished job's poke doesn't cut the wait short.
            let backing_off = backoff.streak() > 0;
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = state.reconcile.notified(), if !backing_off => {}
                () = state.shutdown.cancelled() => break,
            }
        }
        tracing::debug!("reconciler stopped");
    })
}

pub async fn reconcile_once(st: &AppState) -> LabResult<Report> {
    let _guard = st.reconcile_lock.lock().await;
    let mut report = Report::default();
    let known = db::list_machines(&st.db).await?;
    for (kind, provider) in &st.providers {
        let discovered = match provider.list().await {
            Ok(d) => d,
            Err(e) => {
                // Don't mark anything missing on a failed listing.
                tracing::warn!(?kind, error = %e, "provider list failed; skipping");
                continue;
            }
        };
        let mut seen = HashSet::new();
        for d in &discovered {
            let existing = known
                .iter()
                .find(|m| &m.provider == kind && m.backend_ref == d.backend_ref);
            if d.ownership == Ownership::Legacy {
                match existing {
                    Some(rec) if !was_adopted(rec) => {
                        if claim(st, provider, rec).await? {
                            report.claimed += 1;
                        }
                    }
                    // Another instance's machine from before instance ids (or a ghost row
                    // from when labd adopted those): not ours, leave it alone.
                    _ => {
                        tracing::debug!(backend_ref = %d.backend_ref, "ignoring a legacy Testlab machine this labd didn't create");
                        continue;
                    }
                }
            }
            seen.insert(d.backend_ref.as_str());
            match existing {
                Some(rec) => {
                    if update_known(st, provider, rec, d).await? {
                        report.updated += 1;
                    }
                }
                None => {
                    if import(st, kind, provider, d).await? {
                        report.imported += 1;
                    }
                }
            }
        }
        for rec in known
            .iter()
            .filter(|r| &r.provider == kind && !seen.contains(r.backend_ref.as_str()))
        {
            if st.jobs.machine_busy(rec.id) {
                continue;
            }
            if was_adopted(rec) {
                forget(st, rec).await?;
                report.forgotten += 1;
            } else if handle_missing(st, rec).await? {
                report.missing += 1;
            }
        }
    }
    Ok(report)
}

async fn ip_of(provider: &Arc<dyn Provider>, m: &Machine, state: &MachineState) -> Option<String> {
    if *state != MachineState::Running {
        return None;
    }
    match provider.ip_address(&m.backend_ref).await {
        Ok(ip) => ip.or_else(|| m.ip_address.clone()),
        Err(_) => m.ip_address.clone(),
    }
}

async fn update_known(
    st: &AppState,
    provider: &Arc<dyn Provider>,
    m: &Machine,
    d: &DiscoveredMachine,
) -> LabResult<bool> {
    if m.state == MachineState::Archived {
        // Its VM was removed when it was archived; a domain by that name is not its disk.
        return Ok(false);
    }
    // Disk usage changes slowly and constantly: store it quietly, no event.
    db::set_machine_disk_used(&st.db, m.id, d.disk_used_bytes).await?;
    if st.jobs.machine_busy(m.id) {
        return Ok(false); // a job owns this machine's state until it finishes
    }
    let new_state = d.state;
    let ip = ip_of(provider, m, &new_state).await;
    if new_state == m.state && ip == m.ip_address {
        return Ok(false);
    }
    db::set_machine_state(&st.db, m.id, &new_state, ip.as_deref()).await?;
    emit(st, m.id).await?;
    Ok(true)
}

/// Broadcast a machine as stored (so derived fields like `state_changed_at` are current).
async fn emit(st: &AppState, id: Uuid) -> LabResult<()> {
    if let Some(m) = db::get_machine(&st.db, id).await? {
        st.events.send(Event::Machine(m));
    }
    Ok(())
}

/// Stamp a legacy machine labd created with this labd's instance id. A failure is logged
/// and retried next pass; the machine keeps being tracked meanwhile.
async fn claim(st: &AppState, provider: &Arc<dyn Provider>, m: &Machine) -> LabResult<bool> {
    if let Err(e) = provider.claim(&m.backend_ref).await {
        tracing::warn!(machine = %m.name, backend_ref = %m.backend_ref, error = %e, "couldn't claim a legacy machine of this labd");
        return Ok(false);
    }
    tracing::info!(machine = %m.name, backend_ref = %m.backend_ref, "claimed a machine made before instance ids");
    db::audit(
        &st.db,
        None,
        "machine.claim",
        "machine",
        Some(m.id.to_string()),
        serde_json::json!({ "backend_ref": m.backend_ref }),
    )
    .await?;
    Ok(true)
}

/// Remove an adopted row whose machine is gone (or turned out to be another labd's).
async fn forget(st: &AppState, m: &Machine) -> LabResult<()> {
    tracing::warn!(machine = %m.name, backend_ref = %m.backend_ref, "forgetting an adopted machine that is no longer on its backend (or isn't this labd's)");
    db::delete_machine(&st.db, m.id).await?;
    db::audit(
        &st.db,
        None,
        "machine.forget",
        "machine",
        Some(m.id.to_string()),
        serde_json::json!({ "backend_ref": m.backend_ref, "name": m.name, "owner": m.owner_login }),
    )
    .await?;
    st.events.send(Event::MachineDeleted { id: m.id });
    Ok(())
}

async fn handle_missing(st: &AppState, m: &Machine) -> LabResult<bool> {
    if st.jobs.machine_busy(m.id) {
        return Ok(false);
    }
    match m.state {
        // A delete that finished on the backend but not in our DB (e.g. labd restarted).
        MachineState::Deleting => {
            db::delete_machine(&st.db, m.id).await?;
            st.events.send(Event::MachineDeleted { id: m.id });
            Ok(true)
        }
        // A create that never produced a backend machine.
        MachineState::Creating => set_state(st, m, MachineState::Error).await,
        MachineState::Unknown | MachineState::Error | MachineState::Archived => Ok(false),
        _ => set_state(st, m, MachineState::Unknown).await,
    }
}

async fn set_state(st: &AppState, m: &Machine, state: MachineState) -> LabResult<bool> {
    tracing::warn!(machine = %m.name, backend_ref = %m.backend_ref, ?state, "machine not found on its backend");
    db::set_machine_state(&st.db, m.id, &state, None).await?;
    emit(st, m.id).await?;
    Ok(true)
}

async fn import(
    st: &AppState,
    kind: &ProviderKind,
    provider: &Arc<dyn Provider>,
    d: &DiscoveredMachine,
) -> LabResult<bool> {
    let build_prefix = st.images.library().map(|l| l.build_prefix.as_str());
    if d.backend_ref
        .starts_with(crate::images::golden::GOLDEN_PREFIX)
        || build_prefix.is_some_and(|p| d.backend_ref.starts_with(p))
    {
        // A golden-image build VM: owned by its build job, never a machine.
        return Ok(false);
    }
    if d.ownership == Ownership::Legacy {
        return Ok(false); // never adopted: see the module docs
    }
    if !d.managed && !st.config.import_existing_vms {
        // A VM that was on the host before Testlab: leave it out unless asked for.
        return Ok(false);
    }
    let Some(owner) = db::first_admin(&st.db).await? else {
        tracing::debug!(backend_ref = %d.backend_ref, "not importing yet: no admin user exists");
        return Ok(false);
    };
    let name = free_name(st, owner.id, &d.backend_ref).await?;
    // Unmanaged = a pre-existing VM; managed but unknown = Testlab made it, but labd's
    // database doesn't have it (e.g. the DB was reset). Only unmanaged ones are `imported`.
    let imported = !d.managed;
    let mut machine = Machine {
        id: Uuid::new_v4(),
        name,
        owner_id: owner.id,
        owner_login: owner.login.clone(),
        os: d.os_hint.unwrap_or(OsFamily::Linux),
        os_variant: IMPORTED_VARIANT.into(),
        provider: *kind,
        backend_ref: d.backend_ref.clone(),
        state: d.state,
        resources: d.resources.clone(),
        agent_profile_id: None,
        agent_installed: false,
        agent_state: lab_core::AgentState::NotInstalled,
        agent_version: None,
        ip_address: None,
        notes: if imported { IMPORT_NOTE } else { READOPT_NOTE }.into(),
        shared: false,
        imported,
        created_at: db::now(),
        expires_at: None,
        keep_running: false,
        last_activity_at: None,
        idle_stop_at: None,
        idle_stopped_hours: None,
        state_changed_at: db::now(),
        disk_used_gib: None,
        archive: None,
        network_condition: lab_core::NetworkCondition::default(),
        network_error: None,
        stats: None,
        active_consoles: Vec::new(),
        forked_from_machine_id: None,
        forked_from_machine_name: None,
        forked_from_snapshot: None,
    };
    machine.ip_address = ip_of(provider, &machine, &d.state).await;
    db::insert_machine(&st.db, &machine).await?;
    db::set_machine_disk_used(&st.db, machine.id, d.disk_used_bytes).await?;
    db::audit(
        &st.db,
        None,
        "machine.import",
        "machine",
        Some(machine.id.to_string()),
        serde_json::json!({ "backend_ref": d.backend_ref, "owner": owner.login, "managed": d.managed }),
    )
    .await?;
    tracing::info!(backend_ref = %d.backend_ref, owner = %owner.login, "imported existing machine");
    emit(st, machine.id).await?;
    Ok(true)
}

/// A machine name for an imported backend handle that doesn't clash with the owner's others.
async fn free_name(st: &AppState, owner: Uuid, backend_ref: &str) -> LabResult<String> {
    let base: String = backend_ref
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let base = if base.is_empty() {
        "imported".to_owned()
    } else {
        base
    };
    let mut name = base.clone();
    let mut n = 2;
    while db::machine_name_taken(&st.db, owner, &name).await? {
        name = format!("{base}-{n}");
        n += 1;
    }
    Ok(name)
}
