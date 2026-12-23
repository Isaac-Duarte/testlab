//! Keeps the `machines` table in step with what the online compute nodes actually have.
//!
//! READ-ONLY towards backends: it only ever calls `list()`, `ip_address()` and, for legacy
//! machines of its own, `claim()` (which only adds this labd's instance id to the machine's
//! metadata). It updates state/IP (and best-effort disk usage) of known machines and imports
//! unknown backend machines (owned by the first admin). It never starts, stops, creates or
//! deletes anything on a backend.
//!
//! ## Multi-node & offline semantics (§5.2)
//!
//! Machines are keyed by `(node_id, backend_ref)`. Offline compute nodes are skipped without
//! marking their machines `Unknown` or forgetting adopted rows.
//!
//! ## Disconnect recovery invariants (§3.2)
//!
//! * `Create` / `Clone` rows marked `Error` with `setup_incomplete = true` are never silently
//!   flipped back to healthy `Running`/`Stopped` (skipping readiness, `clean` snapshot, or
//!   `netcond`); they stay `Error` for explicit retry or delete.
//! * `Delete` rows kept in `MachineState::Deleting` after a node disconnect are cleanly removed
//!   (DB row, console recordings, `netcond` state, seed files) once the node reconnects and
//!   confirms the domain is gone.
//! * `Restore` rows carrying `restore_target_node_id` adopt their restored domain back into
//!   the existing machine row when the target node reconnects.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    DiscoveredMachine, LabResult, Machine, MachineState, OsFamily, Ownership, Provider,
    ProviderKind,
};
use uuid::Uuid;

use crate::db::{self, MachineWithNode};
use crate::error::{BusyBackoff, is_db_busy};
use crate::events::Event;
use crate::images::store as image_store;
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
    let known = db::list_machines_with_nodes(&st.db).await?;

    let mut skipped_finished = false;
    for node in st.nodes.list() {
        // §5.2: Skip offline nodes cleanly — never clobber their machines to Unknown or forget them.
        if !node.is_online() {
            tracing::trace!(node_id = %node.id, "skipping offline compute node during reconcile");
            continue;
        }
        // Snapshot busy machines and per-machine job-transition epochs BEFORE `provider.list()` so
        // transient hypervisor states sampled mid-job (e.g. QEMU `PAUSED` during `savevm`, or
        // `Stopped` before a cloned VM starts) can never overwrite fresh DB state after the job
        // finishes.
        let fence = st.jobs.snapshot_machine_fence();
        let provider = node.provider();
        let discovered = match provider.list().await {
            Ok(d) => d,
            Err(e) => {
                // Don't mark anything missing on a failed listing.
                tracing::warn!(node_id = %node.id, kind = ?node.kind, error = %e, "node list failed; skipping");
                continue;
            }
        };

        let mut seen = HashSet::new();
        for d in &discovered {
            let existing = known
                .iter()
                .find(|mw| mw.node_id == node.id && mw.machine.backend_ref == d.backend_ref);

            // §3.2 Restore disconnect recovery: if a domain appeared on a node that was the
            // recorded target of an interrupted Restore, adopt it back into that machine row
            // instead of importing a duplicate under first_admin.
            if existing.is_none()
                && let Some(restoring) = known.iter().find(|mw| {
                    mw.restore_target_node_id.as_deref() == Some(node.id.as_str())
                        && mw.machine.backend_ref == d.backend_ref
                })
            {
                seen.insert(d.backend_ref.as_str());
                if fence.is_stale(&st.jobs, restoring.machine.id) {
                    if !st.jobs.machine_busy(restoring.machine.id) {
                        skipped_finished = true;
                    }
                } else if finish_restored_adoption(st, &node.id, &provider, &restoring.machine, d)
                    .await?
                {
                    report.updated += 1;
                }
                continue;
            }

            if d.ownership == Ownership::Legacy {
                match existing {
                    Some(mw) if !was_adopted(&mw.machine) => {
                        if claim(st, &provider, &mw.machine).await? {
                            report.claimed += 1;
                        }
                    }
                    // Another instance's machine from before instance ids (or a ghost row
                    // from when labd adopted those): not ours, leave it alone.
                    _ => {
                        tracing::debug!(node_id = %node.id, backend_ref = %d.backend_ref, "ignoring a legacy Testlab machine this labd didn't create");
                        continue;
                    }
                }
            }
            seen.insert(d.backend_ref.as_str());
            match existing {
                Some(mw) => {
                    if update_known(
                        st,
                        &node.id,
                        &provider,
                        mw,
                        d,
                        &fence,
                        &mut skipped_finished,
                    )
                    .await?
                    {
                        report.updated += 1;
                    }
                }
                None => {
                    if import(st, &node.id, &node.kind, &provider, d).await? {
                        report.imported += 1;
                    }
                }
            }
        }

        for mw in known
            .iter()
            .filter(|mw| mw.node_id == node.id && !seen.contains(mw.machine.backend_ref.as_str()))
        {
            if fence.is_stale(&st.jobs, mw.machine.id) {
                if !st.jobs.machine_busy(mw.machine.id) {
                    skipped_finished = true;
                }
                continue;
            }
            if was_adopted(&mw.machine) {
                forget(st, &mw.machine).await?;
                report.forgotten += 1;
            } else if handle_missing(st, &mw.machine).await? {
                report.missing += 1;
            }
        }
    }
    if skipped_finished {
        // A job finished while `provider.list()` was in flight; schedule one immediate clean pass.
        st.reconcile.notify_one();
    }
    Ok(report)
}

async fn finish_restored_adoption(
    st: &AppState,
    node_id: &str,
    provider: &Arc<dyn Provider>,
    m: &Machine,
    d: &DiscoveredMachine,
) -> LabResult<bool> {
    tracing::info!(
        machine = %m.name,
        node_id,
        backend_ref = %d.backend_ref,
        state = ?d.state,
        "adopted restored domain after reconnect"
    );
    db::set_machine_node_id(&st.db, m.id, node_id).await?;
    db::clear_archive(&st.db, m.id, &d.state).await?;
    let ip = ip_of(provider, m, &d.state).await;
    if ip.is_some() {
        db::set_machine_state(&st.db, m.id, &d.state, ip.as_deref()).await?;
    }
    db::set_machine_disk_used(&st.db, m.id, d.disk_used_bytes).await?;
    emit(st, m.id).await?;
    Ok(true)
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
    node_id: &str,
    provider: &Arc<dyn Provider>,
    mw: &MachineWithNode,
    d: &DiscoveredMachine,
    fence: &crate::jobs::MachineFence,
    skipped_finished: &mut bool,
) -> LabResult<bool> {
    let m = &mw.machine;
    if m.state == MachineState::Archived {
        // Same-node Restore disconnect recovery: adopt if this node was the restore target.
        if mw.restore_target_node_id.as_deref() == Some(node_id) {
            if fence.is_stale(&st.jobs, m.id) {
                if !st.jobs.machine_busy(m.id) {
                    *skipped_finished = true;
                }
                return Ok(false);
            }
            return finish_restored_adoption(st, node_id, provider, m, d).await;
        }
        // Its VM was removed when it was archived; a domain by that name is not its disk.
        return Ok(false);
    }
    // Disk usage changes slowly and constantly: store it quietly, no event.
    db::set_machine_disk_used(&st.db, m.id, d.disk_used_bytes).await?;
    if fence.is_stale(&st.jobs, m.id) {
        if !st.jobs.machine_busy(m.id) {
            *skipped_finished = true;
        }
        return Ok(false); // a job owned or transitioned this machine during this pass
    }
    // §3.2 Create/Clone disconnect recovery: never silently flip a half-initialized Error VM
    // (setup_incomplete = true) back to healthy Running/Stopped.
    if m.state == MachineState::Error && mw.setup_incomplete {
        tracing::debug!(
            machine = %m.name,
            node_id,
            backend_ref = %m.backend_ref,
            observed = ?d.state,
            "preserving Error state on setup_incomplete machine"
        );
        return Ok(false);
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
    st.events.send_machine_deleted(m);
    Ok(())
}

async fn handle_missing(st: &AppState, m: &Machine) -> LabResult<bool> {
    if st.jobs.machine_busy(m.id) {
        return Ok(false);
    }
    match m.state {
        // §3.2: A delete that finished on the backend before a disconnect or restart — clean up
        // the DB row, recordings, netcond state, and seed files now that the domain is gone.
        MachineState::Deleting => {
            let guest = image_store::get_guest(&st.db, &st.secrets, m.id)
                .await
                .ok()
                .flatten();
            crate::api::recordings::cleanup_machine_recordings(st, m.id).await;
            db::delete_machine(&st.db, m.id).await?;
            crate::netcond::forget(st, m).await;
            st.images.release(guest.as_ref()).await;
            st.events.send_machine_deleted(m);
            Ok(true)
        }
        // A create that never produced a backend machine.
        MachineState::Creating => {
            let _ = db::set_machine_setup_incomplete(&st.db, m.id, true).await;
            set_state(st, m, MachineState::Error).await
        }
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
    node_id: &str,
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
        tracing::debug!(node_id, backend_ref = %d.backend_ref, "not importing yet: no admin user exists");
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
        node_id: node_id.to_owned(),
        node_name: st
            .nodes
            .get(node_id)
            .map_or_else(|| node_id.to_owned(), |n| n.display_name()),
        backend_ref: d.backend_ref.clone(),
        state: d.state,
        resources: d.resources.clone(),
        packs: Vec::new(),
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
        iso_boot: false,
        attached_media: Vec::new(),
        hardware: None,
        thermal: None,
        battery: None,
        wifi: None,
        visibility: lab_core::MachineVisibility::Private,
        group_id: None,
        group_name: None,
        tags: Vec::new(),
        shares: Vec::new(),
        can_control: true,
    };
    machine.ip_address = ip_of(provider, &machine, &d.state).await;
    db::insert_machine_on_node(&st.db, &machine, node_id).await?;
    db::set_machine_disk_used(&st.db, machine.id, d.disk_used_bytes).await?;
    db::audit(
        &st.db,
        None,
        "machine.import",
        "machine",
        Some(machine.id.to_string()),
        serde_json::json!({ "node_id": node_id, "backend_ref": d.backend_ref, "owner": owner.login, "managed": d.managed }),
    )
    .await?;
    tracing::info!(node_id, backend_ref = %d.backend_ref, owner = %owner.login, "imported existing machine");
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
