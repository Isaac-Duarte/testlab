//! Idle auto-stop and hibernate-on-idle evaluation and job submission.

use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    IdleAction, JobKind, LabError, LabResult, LifecycleSettings, Machine, MachineState, Provider,
};
use time::OffsetDateTime;

use super::{Now, Report};
use crate::db;
use crate::jobs::JobCtx;
use crate::services::machines::{node_for_machine, run_hibernate, run_stop};
use crate::state::AppState;

pub(super) async fn idle(
    st: &AppState,
    m: &Machine,
    is_ours: bool,
    settings: &LifecycleSettings,
    now: Now,
    report: &mut Report,
) -> LabResult<()> {
    if settings.idle_stop_hours == 0
        || !is_ours
        || m.state != MachineState::Running
        || m.keep_running
        || st.lifecycle.console_open(m.id)
        || st.jobs.machine_busy(m.id)
    {
        return Ok(());
    }
    let since = st.lifecycle.idle_since(m);
    let limit = time::Duration::hours(settings.idle_stop_hours.into());
    if now.wall - since < limit {
        return Ok(());
    }
    match settings.idle_action {
        IdleAction::Stop => {
            stop_idle(st, m, since, settings.idle_stop_hours).await?;
            report.stopped.push(m.id);
        }
        IdleAction::Hibernate => {
            hibernate_idle(st, m, since, settings.idle_stop_hours).await?;
            report.hibernated.push(m.id);
        }
    }
    Ok(())
}

fn still_idle(st: &AppState, prev: &Machine, now: &Machine, since: OffsetDateTime) -> bool {
    !now.keep_running
        && now.last_activity_at == prev.last_activity_at
        && st.lifecycle.idle_since(now) <= since
        && now.state == MachineState::Running
        && !st.lifecycle.console_open(now.id)
}

/// Gracefully shut down `now`, falling back to a forced power-off on timeout/error.
/// Returns `true` if a forced stop was needed.
async fn stop_with_force_fallback(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    now: &Machine,
    hours: u32,
    limit: Duration,
) -> LabResult<bool> {
    match run_stop(
        st.clone(),
        ctx.clone(),
        provider.clone(),
        now.clone(),
        false,
        limit,
    )
    .await
    {
        Ok(()) => Ok(false),
        Err(e) => {
            ctx.log(format!(
                "It didn't shut down ({e}); powering it off instead"
            ))
            .await?;
            // `run_stop` refreshed state back to `Running`, which cleared `idle_stopped_hours`;
            // restore it before powering off.
            db::set_idle_stopped(&st.db, now.id, Some(hours)).await?;
            run_stop(
                st.clone(),
                ctx.clone(),
                provider.clone(),
                now.clone(),
                true,
                limit,
            )
            .await?;
            Ok(true)
        }
    }
}

async fn hibernate_idle(
    st: &AppState,
    m: &Machine,
    since: OffsetDateTime,
    hours: u32,
) -> LabResult<()> {
    let provider = node_for_machine(st, m).await?.provider();
    let limit = Duration::from_secs(st.config.stop_timeout_secs);
    let (st2, m2) = (st.clone(), m.clone());
    st.jobs
        .submit(
            JobKind::Hibernate,
            Some(m.id),
            m.owner_id,
            format!("Hibernating {}: idle for {hours} h", m.name),
            move |ctx| async move {
                // Someone may have used it, or switched Keep running on, since the pass.
                let now = db::get_machine(&st2.db, m2.id)
                    .await?
                    .ok_or_else(|| LabError::not_found("That machine"))?;
                if !still_idle(&st2, &m2, &now, since) {
                    return ctx
                        .update(format!("Kept {} running: it's in use", now.name), Some(1.0))
                        .await;
                }
                // Said on the card once it's hibernated; any other state change clears it.
                db::set_idle_stopped(&st2.db, now.id, Some(hours)).await?;
                match run_hibernate(st2.clone(), ctx.clone(), provider.clone(), now.clone()).await {
                    Ok(()) => {
                        db::audit_system(
                            &st2.db,
                            "machine.hibernate",
                            "machine",
                            Some(now.id.to_string()),
                            serde_json::json!({
                                "name": now.name,
                                "owner": now.owner_login,
                                "reason": "idle",
                                "idle_hours": hours,
                                "idle_since": db::fmt_ts(since),
                                "job_id": ctx.id(),
                            }),
                        )
                        .await?;
                        Ok(())
                    }
                    Err(e @ (LabError::Unsupported { .. } | LabError::Capacity { .. })) => {
                        let fallback_reason = match &e {
                            LabError::Unsupported { .. } => "unsupported",
                            LabError::Capacity { .. } => "capacity",
                            _ => unreachable!(),
                        };
                        let err_msg = e.to_string();
                        tracing::warn!(
                            machine = %now.name,
                            owner = %now.owner_login,
                            reason = fallback_reason,
                            error = %err_msg,
                            "idle hibernate failed; falling back to stop"
                        );
                        ctx.log(format!(
                            "Couldn't hibernate {} ({err_msg}); stopping it instead",
                            now.name
                        ))
                        .await?;
                        // `run_hibernate` refreshed state back to `Running`, which cleared
                        // `idle_stopped_hours`; restore it before stopping.
                        db::set_idle_stopped(&st2.db, now.id, Some(hours)).await?;
                        let forced =
                            stop_with_force_fallback(&st2, &ctx, &provider, &now, hours, limit)
                                .await?;
                        db::audit_system(
                            &st2.db,
                            "machine.stop",
                            "machine",
                            Some(now.id.to_string()),
                            serde_json::json!({
                                "name": now.name,
                                "owner": now.owner_login,
                                "reason": "idle",
                                "idle_hours": hours,
                                "idle_since": db::fmt_ts(since),
                                "force": forced,
                                "fallback_from": "hibernate",
                                "fallback_reason": fallback_reason,
                                "fallback_error": err_msg,
                                "job_id": ctx.id(),
                            }),
                        )
                        .await?;
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            },
        )
        .await?;
    tracing::info!(machine = %m.name, owner = %m.owner_login, idle_since = %db::fmt_ts(since), "hibernating an idle machine");
    Ok(())
}

async fn stop_idle(st: &AppState, m: &Machine, since: OffsetDateTime, hours: u32) -> LabResult<()> {
    let provider = node_for_machine(st, m).await?.provider();
    let limit = Duration::from_secs(st.config.stop_timeout_secs);
    let (st2, m2) = (st.clone(), m.clone());
    let job = st
        .jobs
        .submit(
            JobKind::StopMachine,
            Some(m.id),
            m.owner_id,
            format!("Stopping {}: idle for {hours} h", m.name),
            move |ctx| async move {
                // Someone may have used it, or switched Keep running on, since the pass.
                let now = db::get_machine(&st2.db, m2.id)
                    .await?
                    .ok_or_else(|| LabError::not_found("That machine"))?;
                if !still_idle(&st2, &m2, &now, since) {
                    return ctx
                        .update(format!("Kept {} running: it's in use", now.name), Some(1.0))
                        .await;
                }
                // Said on the card once it's stopped; any other state change clears it.
                db::set_idle_stopped(&st2.db, now.id, Some(hours)).await?;
                let _ = stop_with_force_fallback(&st2, &ctx, &provider, &now, hours, limit).await?;
                Ok(())
            },
        )
        .await?;
    tracing::info!(machine = %m.name, owner = %m.owner_login, idle_since = %db::fmt_ts(since), "stopping an idle machine");
    db::audit_system(
        &st.db,
        "machine.stop",
        "machine",
        Some(m.id.to_string()),
        serde_json::json!({
            "name": m.name,
            "owner": m.owner_login,
            "reason": "idle",
            "idle_hours": hours,
            "idle_since": db::fmt_ts(since),
            "force": false,
            "job_id": job.id,
        }),
    )
    .await
}
