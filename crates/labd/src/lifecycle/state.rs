//! In-memory lifecycle state: monotonic/wall clocks, open console counters, and live/sweep
//! guest CPU/RAM samples.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use lab_core::{DomainSample, LifecycleSettings, Machine, MachineStats};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{GUEST_ACTIVE_CPU_PCT, Now, default_settings};
use crate::db;

/// Non-blocking callback invoked whenever a fresh [`MachineStats`] sample is computed.
pub type MachineStatsListener = Arc<dyn Fn(Uuid, OffsetDateTime, &MachineStats) + Send + Sync>;
/// Non-blocking callback invoked to prune deleted machine IDs from telemetry ring buffers.
pub type MachinePruneListener = Arc<dyn Fn(&HashSet<Uuid>) + Send + Sync>;

pub(super) struct Clocks {
    /// Idle time never counts from before this (labd's start, or the last clock jump).
    pub(super) floor: OffsetDateTime,
    pub(super) last: Option<Now>,
    /// Machine → monotonic time it was first seen expired.
    pub(super) expired_seen: HashMap<Uuid, Duration>,
    /// Machines whose dry-run line was logged already.
    pub(super) dry_run_logged: HashSet<Uuid>,
}

#[derive(Default)]
pub(super) struct Stats {
    /// Previous `(mono, sample)` per running machine for fast live UI CPU% deltas.
    pub(super) live_prev: HashMap<Uuid, (Duration, DomainSample)>,
    /// Latest live CPU/RAM usage per running machine, attached by [`super::decorate`].
    pub(super) current: HashMap<Uuid, MachineStats>,
    /// Previous `(mono, sample)` per running `Ours` machine for sweep-interval average CPU%.
    pub(super) sweep_prev: HashMap<Uuid, (Duration, DomainSample)>,
    /// Last wall-clock time a sweep observed guest CPU `>= GUEST_ACTIVE_CPU_PCT`.
    pub(super) guest_activity: HashMap<Uuid, OffsetDateTime>,
}

/// In-memory lifecycle state, one per labd (in [`crate::state::AppState`]).
pub struct Lifecycle {
    origin: Instant,
    settings: RwLock<LifecycleSettings>,
    consoles: Arc<Mutex<HashMap<Uuid, usize>>>,
    pub(super) clocks: Mutex<Clocks>,
    pub(super) stats: Mutex<Stats>,
    stats_listener: RwLock<Option<MachineStatsListener>>,
    prune_listener: RwLock<Option<MachinePruneListener>>,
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
            stats_listener: RwLock::new(None),
            prune_listener: RwLock::new(None),
        }
    }

    /// Monotonic uptime in seconds since controller state was initialized.
    #[must_use]
    pub fn uptime_secs(&self) -> u64 {
        self.origin.elapsed().as_secs()
    }

    /// Attach a non-blocking observer notified whenever a fresh [`MachineStats`] sample is recorded.
    pub fn set_stats_listener(&self, listener: MachineStatsListener) {
        *crate::write_unpoison(&self.stats_listener) = Some(listener);
    }

    /// Attach a non-blocking observer notified when deleted machine IDs are pruned.
    pub fn set_prune_listener(&self, listener: MachinePruneListener) {
        *crate::write_unpoison(&self.prune_listener) = Some(listener);
    }

    pub(super) fn notify_prune_machines(&self, keep: &HashSet<Uuid>) {
        let listener = crate::read_unpoison(&self.prune_listener).clone();
        if let Some(cb) = listener {
            cb(keep);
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

    pub(super) fn set_settings(&self, s: LifecycleSettings) {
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

    /// Update the live UI CPU/RAM/disk sample for `id` at `now` and notify any telemetry listener.
    pub(super) fn record_live_sample(
        &self,
        id: Uuid,
        now: Now,
        sample: DomainSample,
    ) -> Option<MachineStats> {
        let produced = {
            let mut s = crate::lock_unpoison(&self.stats);
            let prev = s.live_prev.get(&id).copied();
            if let Some((prev_mono, prev_sample)) = prev {
                if sample.cpu_time_ns < prev_sample.cpu_time_ns {
                    // Counter reset after VM reboot: reset baseline and drop stale reading.
                    s.live_prev.insert(id, (now.mono, sample));
                    s.current.remove(&id);
                    return None;
                }
                let elapsed = now.mono.saturating_sub(prev_mono);
                if let Some(cpu_pct) = lab_core::stats::cpu_pct(
                    prev_sample.cpu_time_ns,
                    sample.cpu_time_ns,
                    elapsed,
                    sample.vcpus,
                ) {
                    let stats = MachineStats {
                        cpu_pct,
                        memory_used_mib: sample.memory_used_mib,
                        memory_total_mib: sample.memory_total_mib,
                        disk_used_bytes: sample.disk_used_bytes,
                    };
                    s.current.insert(id, stats.clone());
                    s.live_prev.insert(id, (now.mono, sample));
                    Some(stats)
                } else {
                    None
                }
            } else {
                s.live_prev.insert(id, (now.mono, sample));
                None
            }
        };
        if let Some(ref stats) = produced {
            let listener = crate::read_unpoison(&self.stats_listener).clone();
            if let Some(cb) = listener {
                cb(id, now.wall, stats);
            }
        }
        produced
    }

    /// Update the sweep-interval CPU baseline for a running `Ours` machine; if the average
    /// CPU% across the sweep interval is at least [`GUEST_ACTIVE_CPU_PCT`], records
    /// `now.wall` as guest activity so the idle clock resets.
    pub(super) fn record_sweep_sample(&self, id: Uuid, now: Now, sample: DomainSample) {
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
                if let Some(cpu_pct) = lab_core::stats::cpu_pct(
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
