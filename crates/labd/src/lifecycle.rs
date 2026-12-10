//! Machine lifecycle automation: automatic expiry ("Deletes itself") and idle auto-stop.
//!
//! A background pass ([`sweep`], every [`SWEEP_EVERY`]) looks at every machine. Everything it
//! does goes through the normal jobs (delete, stop), so the UI shows it live, and is
//! audit-logged with the actor `system` and a `reason`.
//!
//! ## What it never touches
//!
//! Only machines that are *ours* (ADR-0003): rows labd created (not imported or re-adopted,
//! see [`crate::reconciler::was_adopted`]) whose backend lists them as [`Ownership::Ours`] in this
//! pass. Legacy, foreign and pre-existing VMs, and every machine of a backend whose listing
//! failed, are left alone. Machines with a job queued or running are skipped too (and the
//! job manager refuses a second job on a machine anyway).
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
//! ## Idle auto-stop
//!
//! A running machine is idle when none of these happened for `idle_stop_hours` (default 4,
//! 0 = off): an API action on it (any successful non-GET request under
//! `/api/machines/{id}`, see [`track_activity`]), an open console session (idle never counts
//! while one is open; closing it counts as activity), a job on it (none may be running; its
//! end counts as activity), sustained guest CPU activity (sweep-interval average CPU
//! utilization `>=` [`GUEST_ACTIVE_CPU_PCT`]), or the machine starting. Idle time also never
//! starts before labd itself started ([`Lifecycle::idle_floor`]), so a restart doesn't stop
//! everything at once. "Keep running" (`keep_running`) opts a machine out. The stop is the
//! normal one: a graceful shutdown, then power off if it doesn't finish within
//! `stop_timeout_secs`.
//!
//! Time comes in as [`Now`] (wall clock + monotonic), so tests drive hours in microseconds.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use lab_core::{
    DomainSample, IdleAction, JobKind, LabError, LabResult, LifecycleSettings, Machine,
    MachineState, MachineStats, Ownership, ProviderKind,
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db;
use crate::error::{BusyBackoff, is_db_busy};
use crate::events::Event;
use crate::reconciler::was_adopted;
use crate::services::machines::{provider_for, run_delete, run_hibernate, run_stop};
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
        idle_action: IdleAction::Stop,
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

struct Clocks {
    /// Idle time never counts from before this (labd's start, or the last clock jump).
    floor: OffsetDateTime,
    last: Option<Now>,
    /// Machine → monotonic time it was first seen expired.
    expired_seen: HashMap<Uuid, Duration>,
    /// Machines whose dry-run line was logged already.
    dry_run_logged: HashSet<Uuid>,
}

#[derive(Default)]
struct Stats {
    /// Previous `(mono, sample)` per running machine for fast live UI CPU% deltas.
    live_prev: HashMap<Uuid, (Duration, DomainSample)>,
    /// Latest live CPU/RAM usage per running machine, attached by [`decorate`].
    current: HashMap<Uuid, MachineStats>,
    /// Previous `(mono, sample)` per running `Ours` machine for sweep-interval average CPU%.
    sweep_prev: HashMap<Uuid, (Duration, DomainSample)>,
    /// Last wall-clock time a sweep observed guest CPU `>= GUEST_ACTIVE_CPU_PCT`.
    guest_activity: HashMap<Uuid, OffsetDateTime>,
}

/// In-memory lifecycle state, one per labd (in [`AppState`]).
pub struct Lifecycle {
    origin: Instant,
    settings: RwLock<LifecycleSettings>,
    consoles: Arc<Mutex<HashMap<Uuid, usize>>>,
    clocks: Mutex<Clocks>,
    stats: Mutex<Stats>,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl Lifecycle {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            settings: RwLock::new(default_settings()),
            consoles: Arc::default(),
            clocks: Mutex::new(Clocks {
                floor: db::now(),
                last: None,
                expired_seen: HashMap::new(),
                dry_run_logged: HashSet::new(),
            }),
            stats: Mutex::new(Stats::default()),
        }
    }

    /// The real clocks.
    pub fn now(&self) -> Now {
        Now {
            wall: db::now(),
            mono: self.origin.elapsed(),
        }
    }

    pub fn settings(&self) -> LifecycleSettings {
        crate::read_unpoison(&self.settings).clone()
    }

    fn set_settings(&self, s: LifecycleSettings) {
        *crate::write_unpoison(&self.settings) = s;
    }

    /// Idle time never starts before this.
    pub fn idle_floor(&self) -> OffsetDateTime {
        crate::lock_unpoison(&self.clocks).floor
    }

    /// Move the idle floor (tests and E2E fake mode, to simulate a labd that has been up
    /// for a while).
    pub fn set_idle_floor(&self, at: OffsetDateTime) {
        crate::lock_unpoison(&self.clocks).floor = at;
    }

    /// A console session on `id` is open until the guard is dropped.
    pub fn console_opened(&self, id: Uuid) -> ConsoleGuard {
        *crate::lock_unpoison(&self.consoles).entry(id).or_default() += 1;
        ConsoleGuard {
            id,
            consoles: self.consoles.clone(),
        }
    }

    pub fn console_open(&self, id: Uuid) -> bool {
        crate::lock_unpoison(&self.consoles)
            .get(&id)
            .is_some_and(|n| *n > 0)
    }

    /// Latest live CPU/RAM usage for a running machine, if sampled.
    pub fn stats_for(&self, id: Uuid) -> Option<MachineStats> {
        crate::lock_unpoison(&self.stats).current.get(&id).cloned()
    }

    /// Drop cached live stats and guest-activity baselines for a machine that is no longer
    /// running.
    pub fn clear_stats(&self, id: Uuid) {
        let mut s = crate::lock_unpoison(&self.stats);
        s.live_prev.remove(&id);
        s.current.remove(&id);
        s.sweep_prev.remove(&id);
        s.guest_activity.remove(&id);
    }

    /// Last wall-clock time sustained guest CPU activity was observed on `id`.
    pub fn guest_activity_at(&self, id: Uuid) -> Option<OffsetDateTime> {
        crate::lock_unpoison(&self.stats)
            .guest_activity
            .get(&id)
            .copied()
    }

    /// Update the live UI CPU/RAM sample for `id` at monotonic time `mono`.
    fn record_live_sample(&self, id: Uuid, mono: Duration, sample: DomainSample) {
        let mut s = crate::lock_unpoison(&self.stats);
        let prev = s.live_prev.get(&id).copied();
        match prev {
            Some((prev_mono, prev_sample)) => {
                if sample.cpu_time_ns < prev_sample.cpu_time_ns {
                    // Counter reset after VM reboot: reset baseline and drop stale reading.
                    s.live_prev.insert(id, (mono, sample));
                    s.current.remove(&id);
                    return;
                }
                let elapsed = mono.saturating_sub(prev_mono);
                if let Some(cpu_pct) = lab_libvirt::stats::cpu_pct(
                    prev_sample.cpu_time_ns,
                    sample.cpu_time_ns,
                    elapsed,
                    sample.vcpus,
                ) {
                    s.current.insert(
                        id,
                        MachineStats {
                            cpu_pct,
                            memory_used_mib: sample.memory_used_mib,
                            memory_total_mib: sample.memory_total_mib,
                        },
                    );
                    s.live_prev.insert(id, (mono, sample));
                }
            }
            None => {
                s.live_prev.insert(id, (mono, sample));
            }
        }
    }

    /// Update the sweep-interval CPU baseline for a running `Ours` machine; if the average
    /// CPU% across the sweep interval is at least [`GUEST_ACTIVE_CPU_PCT`], records
    /// `now.wall` as guest activity so the idle clock resets.
    fn record_sweep_sample(&self, id: Uuid, now: Now, sample: DomainSample) {
        let mut s = crate::lock_unpoison(&self.stats);
        let prev = s.sweep_prev.get(&id).copied();
        match prev {
            Some((prev_mono, prev_sample)) => {
                if sample.cpu_time_ns < prev_sample.cpu_time_ns {
                    // Counter reset after VM reboot: reset baseline without marking active.
                    s.sweep_prev.insert(id, (now.mono, sample));
                    return;
                }
                let elapsed = now.mono.saturating_sub(prev_mono);
                if let Some(cpu_pct) = lab_libvirt::stats::cpu_pct(
                    prev_sample.cpu_time_ns,
                    sample.cpu_time_ns,
                    elapsed,
                    sample.vcpus,
                ) {
                    s.sweep_prev.insert(id, (now.mono, sample));
                    if cpu_pct >= GUEST_ACTIVE_CPU_PCT {
                        s.guest_activity.insert(id, now.wall);
                    }
                }
            }
            None => {
                s.sweep_prev.insert(id, (now.mono, sample));
            }
        }
    }

    /// When `m`'s idle time started: its last API/console/job activity, its last sustained
    /// guest CPU activity, its last state change (e.g. it started), or the idle floor,
    /// whichever is latest.
    pub fn idle_since(&self, m: &Machine) -> OffsetDateTime {
        let floor = self.idle_floor();
        let guest = self.guest_activity_at(m.id);
        [
            Some(floor),
            Some(m.state_changed_at),
            m.last_activity_at,
            guest,
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(floor)
    }
}

/// See [`Lifecycle::console_opened`].
pub struct ConsoleGuard {
    id: Uuid,
    consoles: Arc<Mutex<HashMap<Uuid, usize>>>,
}

impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        let mut map = crate::lock_unpoison(&self.consoles);
        if let Some(n) = map.get_mut(&self.id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&self.id);
            }
        }
    }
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

/// Collect live domain samples from every registered provider. A provider whose stats call
/// fails is logged and skipped.
async fn collect_domain_stats(st: &AppState) -> HashMap<(ProviderKind, String), DomainSample> {
    let mut out = HashMap::new();
    for (kind, provider) in &st.providers {
        match provider.domain_stats().await {
            Ok(samples) => {
                for (backend_ref, sample) in samples {
                    out.insert((*kind, backend_ref), sample);
                }
            }
            Err(e) => {
                tracing::debug!(?kind, error = %e, "lifecycle: domain_stats failed");
            }
        }
    }
    out
}

/// Sample live CPU/RAM stats for running machines (for UI display; does not advance the
/// sweep-interval idle-detection baseline).
pub async fn sample_stats(st: &AppState, now: Now) -> LabResult<()> {
    let machines = db::list_machines(&st.db).await?;
    let has_running = machines.iter().any(|m| m.state == MachineState::Running);
    let samples = if has_running {
        collect_domain_stats(st).await
    } else {
        HashMap::new()
    };
    let mut ids = HashSet::with_capacity(machines.len());
    for m in &machines {
        ids.insert(m.id);
        if m.state == MachineState::Running {
            if let Some(&sample) = samples.get(&(m.provider, m.backend_ref.clone())) {
                st.lifecycle.record_live_sample(m.id, now.mono, sample);
            }
        } else {
            st.lifecycle.clear_stats(m.id);
        }
    }
    let mut s = crate::lock_unpoison(&st.lifecycle.stats);
    s.live_prev.retain(|id, _| ids.contains(id));
    s.current.retain(|id, _| ids.contains(id));
    Ok(())
}

/// Run [`sweep`] every [`SWEEP_EVERY`] and [`sample_stats`] every [`STATS_SAMPLE_EVERY`]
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

/// Backend handles of the machines each backend lists as ours right now. A backend whose
/// listing fails contributes nothing: none of its machines is touched in this pass.
async fn ours(st: &AppState) -> HashSet<(ProviderKind, String)> {
    let mut out = HashSet::new();
    for (kind, provider) in &st.providers {
        match provider.list().await {
            Ok(list) => out.extend(
                list.into_iter()
                    .filter(|d| d.ownership == Ownership::Ours)
                    .map(|d| (*kind, d.backend_ref)),
            ),
            Err(e) => {
                tracing::warn!(?kind, error = %e, "lifecycle: listing failed; leaving its machines alone");
            }
        }
    }
    out
}

/// One pass at time `now`. See the module docs for the rules.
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
    let machines = db::list_machines(&st.db).await?;
    let samples = if machines.iter().any(|m| m.state == MachineState::Running) {
        collect_domain_stats(st).await
    } else {
        HashMap::new()
    };
    for m in machines {
        let is_ours = !was_adopted(&m) && ours.contains(&(m.provider, m.backend_ref.clone()));
        if m.state == MachineState::Running {
            if let Some(&sample) = samples.get(&(m.provider, m.backend_ref.clone())) {
                st.lifecycle.record_live_sample(m.id, now.mono, sample);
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
    let provider = provider_for(st, &m.provider)?;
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

async fn idle(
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

async fn hibernate_idle(
    st: &AppState,
    m: &Machine,
    since: OffsetDateTime,
    hours: u32,
) -> LabResult<()> {
    let provider = provider_for(st, &m.provider)?;
    let (st2, m2) = (st.clone(), m.clone());
    let job = st
        .jobs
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
                if now.keep_running
                    || now.last_activity_at != m2.last_activity_at
                    || st2.lifecycle.idle_since(&now) > since
                    || now.state != MachineState::Running
                    || st2.lifecycle.console_open(now.id)
                {
                    return ctx
                        .update(format!("Kept {} running: it's in use", now.name), Some(1.0))
                        .await;
                }
                // Said on the card once it's hibernated; any other state change clears it.
                db::set_idle_stopped(&st2.db, now.id, Some(hours)).await?;
                run_hibernate(st2, ctx, provider, now).await
            },
        )
        .await?;
    tracing::info!(machine = %m.name, owner = %m.owner_login, idle_since = %db::fmt_ts(since), "hibernating an idle machine");
    db::audit_system(
        &st.db,
        "machine.hibernate",
        "machine",
        Some(m.id.to_string()),
        serde_json::json!({
            "name": m.name,
            "owner": m.owner_login,
            "reason": "idle",
            "idle_hours": hours,
            "idle_since": db::fmt_ts(since),
            "job_id": job.id,
        }),
    )
    .await
}

async fn stop_idle(st: &AppState, m: &Machine, since: OffsetDateTime, hours: u32) -> LabResult<()> {
    let provider = provider_for(st, &m.provider)?;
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
                if now.keep_running
                    || now.last_activity_at != m2.last_activity_at
                    || st2.lifecycle.idle_since(&now) > since
                    || now.state != MachineState::Running
                    || st2.lifecycle.console_open(now.id)
                {
                    return ctx
                        .update(format!("Kept {} running: it's in use", now.name), Some(1.0))
                        .await;
                }
                // Said on the card once it's stopped; any other state change clears it.
                db::set_idle_stopped(&st2.db, now.id, Some(hours)).await?;
                match run_stop(
                    st2.clone(),
                    ctx.clone(),
                    provider.clone(),
                    now.clone(),
                    false,
                    limit,
                )
                .await
                {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        ctx.log(format!(
                            "It didn't shut down ({e}); powering it off instead"
                        ))
                        .await?;
                        run_stop(st2, ctx, provider, now, true, limit).await
                    }
                }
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
