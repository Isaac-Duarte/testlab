//! Keeps the `machines` table in step with what the backends actually have.
//!
//! READ-ONLY towards backends: it only ever calls `list()` and `ip_address()`. It updates
//! state/IP (and best-effort disk usage) of known machines and imports unknown backend
//! machines (owned by the first admin). It never starts, stops, creates or deletes anything
//! on a backend.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    DiscoveredMachine, LabResult, Machine, MachineState, OsFamily, Provider, ProviderKind,
};
use uuid::Uuid;

use crate::db;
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
}

/// Run forever: every `reconcile_interval_secs`, and whenever someone pokes `state.reconcile`.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let every = Duration::from_secs(state.config.reconcile_interval_secs);
        loop {
            match reconcile_once(&state).await {
                Ok(r) if r != Report::default() => tracing::info!(?r, "reconciled"),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "reconcile failed"),
            }
            tokio::select! {
                _ = tokio::time::sleep(every) => {}
                _ = state.reconcile.notified() => {}
                _ = state.shutdown.cancelled() => break,
            }
        }
        tracing::debug!("reconciler stopped");
    })
}

pub async fn reconcile_once(st: &AppState) -> LabResult<Report> {
    let _guard = st.reconcile_lock.lock().await;
    let mut report = Report::default();
    let known = db::list_machines(&st.db).await?;
    for (kind, provider) in st.providers.iter() {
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
            seen.insert(d.backend_ref.as_str());
            let existing = known
                .iter()
                .find(|m| &m.provider == kind && m.backend_ref == d.backend_ref);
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
            if handle_missing(st, rec).await? {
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
        MachineState::Unknown | MachineState::Error => Ok(false),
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
    if d.backend_ref
        .starts_with(crate::images::golden::GOLDEN_PREFIX)
    {
        // A golden-image build VM: owned by its build job, never a machine.
        return Ok(false);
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
        os_variant: "imported".into(),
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
        gpu: false,
        imported,
        created_at: db::now(),
        expires_at: None,
        state_changed_at: db::now(),
        disk_used_gib: None,
        archive: None,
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
