//! Periodic lifecycle sweep: stats sampling, clock-jump detection, automatic expiry, and
//! idle-action dispatch.
//!
//! Keyed by `(node_id, backend_ref)` and skips offline compute nodes quietly (§5.2).

use std::collections::{HashMap, HashSet};

use lab_core::{
    DomainSample, JobKind, LabError, LabResult, LifecycleSettings, Machine, MachineState, Ownership,
};
use time::OffsetDateTime;
use uuid::Uuid;

use super::idle::idle;
use super::{CLOCK_JUMP, EXPIRY_GRACE, EXPIRY_WARN, Now, Report};
use crate::db;
use crate::error::is_db_busy;
use crate::events::Event;
use crate::reconciler::was_adopted;
use crate::services::machines::{node_for_machine, run_delete};
use crate::state::AppState;

/// Collect live domain samples from every online compute node, keyed by `(node_id, backend_ref)`.
/// Offline nodes are skipped quietly; a node whose stats call fails is logged and skipped.
async fn collect_domain_stats(st: &AppState) -> HashMap<(String, String), DomainSample> {
    let mut out = HashMap::new();
    for node in st.nodes.online_nodes() {
        let provider = node.provider();
        match provider.domain_stats().await {
            Ok(samples) => {
                for (backend_ref, sample) in samples {
                    out.insert((node.id.clone(), backend_ref), sample);
                }
            }
            Err(e) => {
                tracing::debug!(node_id = %node.id, kind = ?node.kind, error = %e, "lifecycle: domain_stats failed");
            }
        }
    }
    out
}

/// Sample live CPU/RAM stats for running machines (for UI display; does not advance the
/// sweep-interval idle-detection baseline).
pub async fn sample_stats(st: &AppState, now: Now) -> LabResult<()> {
    let machines = db::list_machines_with_nodes(&st.db).await?;
    let has_running = machines
        .iter()
        .any(|mw| mw.machine.state == MachineState::Running);
    let samples = if has_running {
        collect_domain_stats(st).await
    } else {
        HashMap::new()
    };
    let mut ids = HashSet::with_capacity(machines.len());
    for mw in &machines {
        let m = &mw.machine;
        ids.insert(m.id);
        if m.state == MachineState::Running {
            if let Some(&sample) = samples.get(&(mw.node_id.clone(), m.backend_ref.clone())) {
                let _ = st.lifecycle.record_live_sample(m.id, now, sample);
            }
        } else {
            st.lifecycle.clear_stats(m.id);
        }
    }
    {
        let mut s = crate::lock_unpoison(&st.lifecycle.stats);
        s.live_prev.retain(|id, _| ids.contains(id));
        s.current.retain(|id, _| ids.contains(id));
    }
    st.lifecycle.notify_prune_machines(&ids);
    Ok(())
}

/// `(node_id, backend_ref)` handles of the machines each online node lists as ours right now.
/// Offline nodes and nodes whose listing fails contribute nothing: their machines pause safely
/// until reconnect (§5.2).
async fn ours(st: &AppState) -> HashSet<(String, String)> {
    let mut out = HashSet::new();
    for node in st.nodes.online_nodes() {
        let provider = node.provider();
        match provider.list().await {
            Ok(list) => out.extend(
                list.into_iter()
                    .filter(|d| d.ownership == Ownership::Ours)
                    .map(|d| (node.id.clone(), d.backend_ref)),
            ),
            Err(e) => {
                tracing::warn!(node_id = %node.id, kind = ?node.kind, error = %e, "lifecycle: listing failed; leaving its machines alone");
            }
        }
    }
    out
}

/// One pass at time `now`. See the parent module docs for the rules.
pub async fn sweep(st: &AppState, now: Now) -> LabResult<Report> {
    let mut report = Report::default();
    {
        let mut c = crate::lock_unpoison(&st.lifecycle.clocks);
        if let Some(last) = c.last {
            let wall = (now.wall - last.wall).as_seconds_f64();
            let mono = now.mono.saturating_sub(last.mono).as_secs_f64();
            if (wall - mono).abs() > CLOCK_JUMP.as_secs_f64() {
                tracing::warn!(
                    wall_secs = wall,
                    monotonic_secs = mono,
                    "the wall clock jumped: restarting every expiry and idle wait"
                );
                c.floor = c.floor.max(now.wall);
                c.expired_seen.clear();
                crate::lock_unpoison(&st.lifecycle.stats)
                    .guest_activity
                    .clear();
                report.clock_jump = true;
            }
        }
        c.last = Some(now);
    }
    let settings = st.lifecycle.settings();
    let ours = ours(st).await;
    let machines = db::list_machines_with_nodes(&st.db).await?;
    let samples = if machines
        .iter()
        .any(|mw| mw.machine.state == MachineState::Running)
    {
        collect_domain_stats(st).await
    } else {
        HashMap::new()
    };
    for mw in machines {
        let m = mw.machine;
        let key = (mw.node_id, m.backend_ref.clone());
        let is_ours = !was_adopted(&m) && ours.contains(&key);
        if m.state == MachineState::Running {
            if let Some(&sample) = samples.get(&key) {
                let _ = st.lifecycle.record_live_sample(m.id, now, sample);
                if is_ours {
                    st.lifecycle.record_sweep_sample(m.id, now, sample);
                }
            }
        } else {
            st.lifecycle.clear_stats(m.id);
        }
        // A busy database ends the pass (the loop backs off); other errors skip one machine.
        if let Err(e) = expiry(st, &m, is_ours, &settings, now, &mut report).await {
            if is_db_busy(&e) {
                return Err(e);
            }
            tracing::warn!(machine = %m.name, error = %e, "lifecycle: expiry check failed");
        }
        if let Err(e) = idle(st, &m, is_ours, &settings, now, &mut report).await {
            if is_db_busy(&e) {
                return Err(e);
            }
            tracing::warn!(machine = %m.name, error = %e, "lifecycle: idle check failed");
        }
    }
    // The audit log is kept for the retention set on the Team page (ADR-0002 #10).
    match crate::api::team::prune_audit(&st.db, now.wall).await {
        Ok(n) => report.audit_pruned = n,
        Err(e) if is_db_busy(&e) => return Err(e),
        Err(e) => tracing::warn!(error = %e, "lifecycle: pruning the audit log failed"),
    }
    match super::retention::prune_retention(st, now.wall).await {
        Ok(r) if !r.is_empty() => {
            tracing::info!(?r, "lifecycle: retention sweep pruned stale records");
        }
        Ok(_) => {}
        Err(e) if is_db_busy(&e) => return Err(e),
        Err(e) => tracing::warn!(error = %e, "lifecycle: retention sweep failed"),
    }
    // Forget machines that are gone.
    {
        let ids: HashSet<Uuid> = db::list_machines(&st.db)
            .await?
            .iter()
            .map(|m| m.id)
            .collect();
        let mut c = crate::lock_unpoison(&st.lifecycle.clocks);
        c.expired_seen.retain(|id, _| ids.contains(id));
        c.dry_run_logged.retain(|id| ids.contains(id));
        let mut s = crate::lock_unpoison(&st.lifecycle.stats);
        s.live_prev.retain(|id, _| ids.contains(id));
        s.current.retain(|id, _| ids.contains(id));
        s.sweep_prev.retain(|id, _| ids.contains(id));
        s.guest_activity.retain(|id, _| ids.contains(id));
        drop(s);
        st.lifecycle.notify_prune_machines(&ids);
    }
    Ok(report)
}

async fn expiry(
    st: &AppState,
    m: &Machine,
    is_ours: bool,
    settings: &LifecycleSettings,
    now: Now,
    report: &mut Report,
) -> LabResult<()> {
    let forget = || {
        crate::lock_unpoison(&st.lifecycle.clocks)
            .expired_seen
            .remove(&m.id);
    };
    let Some(at) = m.expires_at else {
        forget();
        return Ok(());
    };
    let eligible = is_ours
        && !matches!(
            m.state,
            MachineState::Archived | MachineState::Creating | MachineState::Deleting
        );
    if !eligible {
        forget();
        return Ok(());
    }
    let (set_at, warned_at) = db::machine_expiry_meta(&st.db, m.id).await?;
    // The warning: once per date, a day before (or now, if labd missed that moment).
    if settings.expiry_enabled && at - now.wall <= EXPIRY_WARN && warned_at.is_none() {
        db::set_expiry_warned(&st.db, m.id, now.wall).await?;
        db::audit_system(
            &st.db,
            "machine.expiry_warning",
            "machine",
            Some(m.id.to_string()),
            serde_json::json!({ "name": m.name, "owner": m.owner_login, "expires_at": db::fmt_ts(at) }),
        )
        .await?;
        tracing::info!(machine = %m.name, owner = %m.owner_login, expires_at = %db::fmt_ts(at), "machine deletes itself soon: warned");
        if let Some(fresh) = db::get_machine(&st.db, m.id).await? {
            st.events.send(Event::Machine(fresh));
        }
        st.webhooks.emit_deduped(
            st,
            &format!("machine_expiring:{}", m.id),
            lab_core::WebhookEventKind::MachineExpiring,
            format!("Machine '{}' expiring soon", m.name),
            format!(
                "Machine '{}' (owner: {}) is scheduled for automatic deletion at {}.",
                m.name,
                m.owner_login,
                db::fmt_ts(at)
            ),
            serde_json::json!({
                "machine_id": m.id,
                "machine_name": m.name,
                "owner": m.owner_login,
                "expires_at": db::fmt_ts(at),
            }),
        );
        report.warned.push(m.id);
    }
    if at > now.wall {
        forget();
        return Ok(());
    }
    // Expired. Wait out the grace period on the monotonic clock.
    let seen = *crate::lock_unpoison(&st.lifecycle.clocks)
        .expired_seen
        .entry(m.id)
        .or_insert(now.mono);
    let waited = now.mono.saturating_sub(seen) >= EXPIRY_GRACE;
    let fresh_date = set_at.is_some_and(|s| now.wall - s < EXPIRY_GRACE);
    if !waited || fresh_date {
        tracing::debug!(machine = %m.name, waited, fresh_date, "expired; waiting before deleting it");
        return Ok(());
    }
    if st.jobs.machine_busy(m.id) {
        tracing::debug!(machine = %m.name, "expired, but a job is running on it; trying again later");
        return Ok(());
    }
    if !settings.expiry_enabled {
        let first = crate::lock_unpoison(&st.lifecycle.clocks)
            .dry_run_logged
            .insert(m.id);
        if first {
            tracing::info!(machine = %m.name, owner = %m.owner_login, expires_at = %db::fmt_ts(at), "dry run: automatic deletion is off, so this expired machine is kept");
        }
        report.would_delete.push(m.id);
        return Ok(());
    }
    delete_expired(st, m, at).await?;
    report.deleted.push(m.id);
    Ok(())
}

async fn delete_expired(st: &AppState, m: &Machine, at: OffsetDateTime) -> LabResult<()> {
    let provider = node_for_machine(st, m).await?.provider();
    let (st2, m2) = (st.clone(), m.clone());
    let job = st
        .jobs
        .submit(
            JobKind::DeleteMachine,
            Some(m.id),
            m.owner_id,
            format!("Deleting {}: its expiry date passed", m.name),
            move |ctx| async move {
                // The owner may have extended or cleared the date since the pass decided.
                let now = db::get_machine(&st2.db, m2.id)
                    .await?
                    .ok_or_else(|| LabError::not_found("That machine"))?;
                if now.expires_at != m2.expires_at || !st2.lifecycle.settings().expiry_enabled {
                    return ctx
                        .update(
                            format!("Kept {}: its expiry date changed", now.name),
                            Some(1.0),
                        )
                        .await;
                }
                run_delete(st2, ctx, now, provider).await
            },
        )
        .await?;
    tracing::info!(machine = %m.name, owner = %m.owner_login, expires_at = %db::fmt_ts(at), "deleting an expired machine");
    db::audit_system(
        &st.db,
        "machine.delete",
        "machine",
        Some(m.id.to_string()),
        serde_json::json!({
            "name": m.name,
            "owner": m.owner_login,
            "reason": "expired",
            "expires_at": db::fmt_ts(at),
            "job_id": job.id,
        }),
    )
    .await
}
