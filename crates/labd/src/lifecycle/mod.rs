//! Machine lifecycle automation: automatic expiry ("Deletes itself") and idle auto-stop/hibernate.
//!
//! A background pass ([`sweep()`], every [`SWEEP_EVERY`]) looks at every machine. Everything it
//! does goes through the normal jobs (delete, stop, hibernate), so the UI shows it live, and is
//! audit-logged with the actor `system` and a `reason`.
//!
//! ## What it never touches
//!
//! Only machines that are *ours* (ADR-0003): rows labd created (not imported or re-adopted,
//! see [`crate::reconciler::was_adopted`]) whose backend lists them as [`lab_core::Ownership::Ours`]
//! in this pass. Legacy, foreign and pre-existing VMs, and every machine of a backend whose
//! listing failed, are left alone. Machines with a job queued or running are skipped too (and
//! the job manager refuses a second job on a machine anyway).
//!
//! ## Expiry
//!
//! * A warning a day before ([`EXPIRY_WARN`]): `machine.expiry_warning` in the audit log
//!   (admins see it on the machine's Activity tab), once per date. Owners see "Deletes
//!   itself tomorrow" on the card and machine page, from `expires_at`.
//! * Deleted only once the date has passed **and** labd has seen it expired for
//!   [`EXPIRY_GRACE`] of monotonic time (so a wall-clock jump, or a restart, never deletes
//!   anything at once) **and** the date was set at least [`EXPIRY_GRACE`] ago.
//! * A detected wall-clock jump ([`CLOCK_JUMP`]) restarts all of those waits, and the idle
//!   clocks below.
//! * Switchable (`expiry_enabled`, default on). While it's off, labd logs once per machine
//!   what it would have deleted ("dry run") and deletes nothing.
//! * Archived machines aren't deleted (they hold no RAM; their copy is deliberate).
//!
//! ## Idle auto-stop / hibernate
//!
//! A running machine is idle when none of these happened for `idle_stop_hours` (default 4,
//! 0 = off): an API action on it (any successful non-GET request under
//! `/api/machines/{id}`, see [`track_activity`]), an open console session (idle never counts
//! while one is open; closing it counts as activity), a job on it (none may be running; its
//! end counts as activity), sustained guest CPU activity (sweep-interval average CPU
//! utilization `>=` [`GUEST_ACTIVE_CPU_PCT`]), or the machine starting. Idle time also never
//! starts before labd itself started ([`Lifecycle::idle_floor`]), so a restart doesn't stop
//! everything at once. "Keep running" (`keep_running`) opts a machine out.
//!
//! Time comes in as [`Now`] (wall clock + monotonic), so tests drive hours in microseconds.

mod idle;
pub mod retention;
mod state;
mod sweep;

pub use state::{ConsoleGuard, Lifecycle, MachinePruneListener, MachineStatsListener};
pub use sweep::{sample_stats, sweep};

use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use lab_core::{IdleAction, LabResult, LifecycleSettings, Machine, MachineState};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db;
use crate::error::{BusyBackoff, is_db_busy};
use crate::events::Event;
use crate::reconciler::was_adopted;
use crate::state::AppState;

/// How often the background pass runs.
pub const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// How often live VM CPU/RAM stats are sampled for the UI between lifecycle sweeps.
pub const STATS_SAMPLE_EVERY: Duration = Duration::from_secs(15);
/// Sweep-interval average guest CPU utilization (`0.0..=100.0`) at or above which a running
/// machine is treated as actively in use and its idle auto-stop clock resets.
pub const GUEST_ACTIVE_CPU_PCT: f32 = 5.0;
/// An expired machine is deleted only after labd has seen it expired for this long
/// (monotonic time), and only if its date was set at least this long ago.
pub const EXPIRY_GRACE: Duration = Duration::from_mins(10);
/// The owner is warned this long before the machine deletes itself.
pub const EXPIRY_WARN: time::Duration = time::Duration::hours(24);
/// Wall clock and monotonic clock disagreeing by more than this between two passes = the
/// clock jumped (NTP step, someone set the date): every expiry and idle wait starts over.
pub const CLOCK_JUMP: Duration = Duration::from_secs(120);
/// Largest `idle_stop_hours` accepted (30 days).
pub const MAX_IDLE_HOURS: u32 = 720;
pub const DEFAULT_IDLE_HOURS: u32 = 4;

/// Settings-table keys (internal settings, not reachable through `/api/settings`).
pub const EXPIRY_KEY: &str = "lifecycle.expiry_enabled";
pub const IDLE_KEY: &str = "lifecycle.idle_stop_hours";
pub const IDLE_ACTION_KEY: &str = "lifecycle.idle_action";

pub fn default_settings() -> LifecycleSettings {
    LifecycleSettings {
        expiry_enabled: true,
        idle_stop_hours: DEFAULT_IDLE_HOURS,
        idle_action: IdleAction::Hibernate,
    }
}

/// A point in time as the sweep sees it: the wall clock (compared with stored timestamps)
/// and a monotonic reading (for waits that a clock jump mustn't shorten).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Now {
    pub wall: OffsetDateTime,
    /// Monotonic time since labd started.
    pub mono: Duration,
}

impl Now {
    /// `d` later on both clocks (tests).
    #[must_use]
    pub fn after(self, d: Duration) -> Self {
        Self {
            wall: self.wall + d,
            mono: self.mono + d,
        }
    }
}

/// What one pass did (tests, logs).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Report {
    /// Expiry warnings given.
    pub warned: Vec<Uuid>,
    /// Delete jobs submitted.
    pub deleted: Vec<Uuid>,
    /// Expired machines left alone because expiry is off (dry run).
    pub would_delete: Vec<Uuid>,
    /// Idle stop jobs submitted.
    pub stopped: Vec<Uuid>,
    /// Idle hibernate jobs submitted.
    pub hibernated: Vec<Uuid>,
    /// A wall-clock jump was detected in this pass.
    pub clock_jump: bool,
    /// Audit entries deleted for being older than the configured retention period.
    pub audit_pruned: u64,
}

/// Load the settings into memory (at startup; afterwards `PATCH /api/host/lifecycle` keeps
/// them in step).
pub async fn init(st: &AppState) -> LabResult<()> {
    let d = default_settings();
    st.lifecycle.set_settings(LifecycleSettings {
        expiry_enabled: db::get_setting(&st.db, EXPIRY_KEY)
            .await?
            .unwrap_or(d.expiry_enabled),
        idle_stop_hours: db::get_setting(&st.db, IDLE_KEY)
            .await?
            .unwrap_or(d.idle_stop_hours),
        idle_action: db::get_setting(&st.db, IDLE_ACTION_KEY)
            .await?
            .unwrap_or(d.idle_action),
    });
    Ok(())
}

/// Save new settings (admin, already checked) and use them from now on.
pub async fn save_settings(st: &AppState, s: &LifecycleSettings, by: &str) -> LabResult<()> {
    db::set_setting_by(&st.db, EXPIRY_KEY, &s.expiry_enabled, by).await?;
    db::set_setting_by(&st.db, IDLE_KEY, &s.idle_stop_hours, by).await?;
    db::set_setting_by(&st.db, IDLE_ACTION_KEY, &s.idle_action, by).await?;
    st.lifecycle.set_settings(s.clone());
    Ok(())
}

/// When idle auto-stop would stop `m` if nothing happens (see [`Machine::idle_stop_at`]).
pub fn idle_stop_at(st: &AppState, m: &Machine) -> Option<OffsetDateTime> {
    let hours = st.lifecycle.settings().idle_stop_hours;
    if hours == 0
        || m.keep_running
        || m.state != MachineState::Running
        || was_adopted(m)
        || st.lifecycle.console_open(m.id)
        || st.jobs.machine_busy(m.id)
    {
        return None;
    }
    Some(st.lifecycle.idle_since(m) + time::Duration::hours(hours.into()))
}

/// Fill in the derived lifecycle fields and live stats of a machine on its way out of the API.
pub fn decorate(st: &AppState, m: &mut Machine) {
    m.idle_stop_at = idle_stop_at(st, m);
    if m.state == MachineState::Running {
        m.stats = st.lifecycle.stats_for(m.id);
    } else {
        st.lifecycle.clear_stats(m.id);
        m.stats = None;
    }
    m.active_consoles = st.active_consoles.sessions_for(m.id);
}

/// Note activity on a machine now and tell the UI (its idle countdown restarts).
pub async fn touch(st: &AppState, id: Uuid) {
    match db::touch_machine(&st.db, id, db::now()).await {
        Ok(true) => {
            if let Ok(Some(mut m)) = db::get_machine(&st.db, id).await {
                decorate(st, &mut m);
                st.events.send(Event::Machine(m));
            }
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(machine = %id, error = %e, "couldn't record activity"),
    }
}

/// The machine id in an API path like `/machines/{id}/...` (with or without `/api`).
pub fn machine_in_path(path: &str) -> Option<Uuid> {
    let mut parts = path.split('/').skip_while(|p| *p != "machines");
    parts.next()?;
    parts.next()?.parse().ok()
}

/// Middleware: a successful non-GET request on `/machines/{id}...` is activity on it.
pub async fn track_activity(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let id = if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        None
    } else {
        machine_in_path(req.uri().path())
    };
    let resp = next.run(req).await;
    if let Some(id) = id
        && resp.status().is_success()
    {
        touch(&st, id).await;
    }
    resp
}

/// Run [`sweep()`] every [`SWEEP_EVERY`] and [`sample_stats`] every [`STATS_SAMPLE_EVERY`]
/// until shutdown.
pub fn spawn(st: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = BusyBackoff::new("lifecycle", SWEEP_EVERY, Duration::from_secs(600));
        let mut next_sweep = tokio::time::Instant::now() + SWEEP_EVERY;
        let mut next_stats = tokio::time::Instant::now() + STATS_SAMPLE_EVERY;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(next_sweep) => {
                    let now = st.lifecycle.now();
                    let wait = match sweep(&st, now).await {
                        Err(e) if is_db_busy(&e) => backoff.busy(&e),
                        Err(e) => {
                            tracing::warn!(error = %e, "lifecycle pass failed");
                            backoff.ok()
                        }
                        Ok(r) => {
                            if r != Report::default() {
                                tracing::info!(?r, "lifecycle pass");
                            }
                            backoff.ok()
                        }
                    };
                    let t = tokio::time::Instant::now();
                    next_sweep = t + wait;
                    next_stats = t + STATS_SAMPLE_EVERY;
                }
                () = tokio::time::sleep_until(next_stats) => {
                    let now = st.lifecycle.now();
                    if let Err(e) = sample_stats(&st, now).await
                        && !is_db_busy(&e)
                    {
                        tracing::debug!(error = %e, "stats sampling failed");
                    }
                    next_stats = tokio::time::Instant::now() + STATS_SAMPLE_EVERY;
                }
                () = st.shutdown.cancelled() => break,
            }
        }
        tracing::debug!("lifecycle stopped");
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_ids_in_paths() {
        let id = Uuid::new_v4();
        assert_eq!(machine_in_path(&format!("/machines/{id}/stop")), Some(id));
        assert_eq!(machine_in_path(&format!("/api/machines/{id}")), Some(id));
        assert_eq!(machine_in_path("/machines"), None);
        assert_eq!(machine_in_path("/machines/nope/start"), None);
        assert_eq!(machine_in_path(&format!("/jobs/{id}/cancel")), None);
    }

    #[test]
    fn console_guards_count() {
        let l = Lifecycle::new();
        let id = Uuid::new_v4();
        let a = l.console_opened(id);
        let b = l.console_opened(id);
        assert!(l.console_open(id));
        drop(a);
        assert!(l.console_open(id));
        drop(b);
        assert!(!l.console_open(id));
    }
}
