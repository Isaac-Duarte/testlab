//! Console tickets and in-memory active session tracking.
//!
//! * [`ConsoleTickets`]: single-use 60 s tokens handed out by `POST /api/machines/{id}/console`
//!   and `POST /api/images/builds/{job_id}/console`, redeemed once by `GET /api/console/ws`.
//! * [`ActiveConsoles`]: live console sessions per machine or build job (their `guacd` connection
//!   id for read-only live join, viewer list, and active recording ids).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lab_core::{ActiveConsoleSession, ConsoleEndpoint, ConsoleProtocol};
use lab_guac::{ClientInfo, RecordingControl};
use time::OffsetDateTime;
use uuid::Uuid;

pub const TICKET_TTL: Duration = Duration::from_secs(60);
/// Unredeemed tickets kept at most (a runaway client can't grow the map without bound).
const MAX_TICKETS: usize = 10_000;

/// What a console ticket opens: a user machine or an active golden/cloud image build VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketTarget {
    /// A regular Testlab machine (`machines.id`).
    Machine(Uuid),
    /// An active golden/cloud image build VM tracked by its `BuildGolden` job (`jobs.id`).
    BuildJob {
        job_id: Uuid,
        /// Human-readable VM/build label for logs and audit entries.
        label: String,
    },
}

impl TicketTarget {
    /// Target UUID used to key live sessions in [`ActiveConsoles`].
    #[must_use]
    pub const fn session_key(&self) -> Uuid {
        match self {
            Self::Machine(id) => *id,
            Self::BuildJob { job_id, .. } => *job_id,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Ticket {
    pub user_id: Uuid,
    pub target: TicketTarget,
    /// Compute node id owning the VM (used to lazily bind a `TcpBridge` on remote nodes).
    pub node_id: String,
    /// Hypervisor backend reference passed to `StreamTarget::Console` when binding `TcpBridge`.
    pub backend_ref: String,
    pub endpoint: ConsoleEndpoint,
    pub client: ClientInfo,
    /// Open in read-only watch mode (`read-only=true`, client input dropped).
    pub read_only: bool,
    /// When `Some`, join this active `guacd` connection id (`select,<id>;`) and keep its
    /// protocol instead of opening a brand-new connection; falls back to `endpoint` if the
    /// session closed before upgrade.
    pub join_target: Option<(String, ConsoleProtocol)>,
    /// Record the server-to-client Guacamole stream to `<data_dir>/recordings/<recording_id>.guac`.
    pub record: bool,
    /// Pre-allocated recording UUID when `record` is true.
    pub recording_id: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedeemError {
    /// Never issued, already used, or evicted.
    Unknown,
    Expired,
}

pub struct ConsoleTickets {
    ttl: Duration,
    map: Mutex<HashMap<String, (Instant, Ticket)>>,
}

impl Default for ConsoleTickets {
    fn default() -> Self {
        Self::with_ttl(TICKET_TTL)
    }
}

impl ConsoleTickets {
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            map: Mutex::new(HashMap::new()),
        }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Store `t` and return its token (256 random bits, hex).
    pub fn issue(&self, t: Ticket) -> String {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let now = Instant::now();
        let mut map = crate::lock_unpoison(&self.map);
        map.retain(|_, (exp, _)| *exp > now);
        if map.len() >= MAX_TICKETS
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (exp, _))| *exp)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(token.clone(), (now + self.ttl, t));
        token
    }

    /// Take the ticket for `token`; it can't be redeemed twice, whatever the outcome.
    pub fn redeem(&self, token: &str) -> Result<Ticket, RedeemError> {
        let (exp, t) = crate::lock_unpoison(&self.map)
            .remove(token)
            .ok_or(RedeemError::Unknown)?;
        if Instant::now() >= exp {
            return Err(RedeemError::Expired);
        }
        Ok(t)
    }

    pub fn len(&self) -> usize {
        crate::lock_unpoison(&self.map).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One live console connection currently being relayed by `labd`.
#[derive(Debug, Clone)]
pub struct LiveConsoleEntry {
    pub session_id: Uuid,
    /// Target UUID: `machines.id` for machine consoles, or `jobs.id` for image-build consoles.
    pub machine_id: Uuid,
    pub user_login: String,
    pub guacd_connection_id: String,
    pub protocol: ConsoleProtocol,
    pub read_only: bool,
    pub recording_id: Option<Uuid>,
    pub started_at: OffsetDateTime,
}

impl LiveConsoleEntry {
    fn to_api(&self) -> ActiveConsoleSession {
        ActiveConsoleSession {
            session_id: self.session_id,
            user_login: self.user_login.clone(),
            read_only: self.read_only,
            protocol: self.protocol,
            recording_id: self.recording_id,
            started_at: self.started_at,
        }
    }
}

/// Internal entry combining a live browser console session with its optional recording control.
#[derive(Debug, Clone)]
struct StoredConsoleEntry {
    entry: LiveConsoleEntry,
    recording_control: Option<RecordingControl>,
}

/// Active background headless `.guac` recording tracked for pause/resume and `elapsed_ms` lookup.
#[derive(Debug, Clone)]
struct HeadlessRecordingEntry {
    recording_id: Uuid,
    control: RecordingControl,
}

#[derive(Default)]
struct ActiveConsolesInner {
    by_machine: HashMap<Uuid, Vec<StoredConsoleEntry>>,
    headless_recordings: HashMap<Uuid, Vec<HeadlessRecordingEntry>>,
    /// Reference count of active [`MachineRecordingPauseGuard`]s per machine so nested or
    /// concurrent secret injections keep recordings paused until the last guard drops.
    pause_counts: HashMap<Uuid, usize>,
}

impl ActiveConsolesInner {
    fn is_paused(&self, machine_id: Uuid) -> bool {
        self.pause_counts.get(&machine_id).copied().unwrap_or(0) > 0
    }

    fn set_all_paused(&self, machine_id: Uuid, paused: bool) {
        if let Some(list) = self.by_machine.get(&machine_id) {
            for item in list {
                if let Some(ctrl) = &item.recording_control {
                    ctrl.set_paused(paused);
                }
            }
        }
        if let Some(list) = self.headless_recordings.get(&machine_id) {
            for item in list {
                item.control.set_paused(paused);
            }
        }
    }
}

/// Tracks active console sessions and background headless recordings per machine in memory.
#[derive(Clone, Default)]
pub struct ActiveConsoles {
    inner: Arc<Mutex<ActiveConsolesInner>>,
}

/// RAII guard that removes a console session from [`ActiveConsoles`] on drop.
pub struct ActiveConsoleGuard {
    inner: Arc<Mutex<ActiveConsolesInner>>,
    machine_id: Uuid,
    session_id: Uuid,
}

impl Drop for ActiveConsoleGuard {
    fn drop(&mut self) {
        let mut inner = crate::lock_unpoison(&self.inner);
        if let Some(list) = inner.by_machine.get_mut(&self.machine_id) {
            list.retain(|e| e.entry.session_id != self.session_id);
            if list.is_empty() {
                inner.by_machine.remove(&self.machine_id);
            }
        }
    }
}

/// RAII guard that unregisters a headless background `.guac` recording on drop.
pub struct ActiveHeadlessRecordingGuard {
    inner: Arc<Mutex<ActiveConsolesInner>>,
    machine_id: Uuid,
    recording_id: Uuid,
}

impl Drop for ActiveHeadlessRecordingGuard {
    fn drop(&mut self) {
        let mut inner = crate::lock_unpoison(&self.inner);
        if let Some(list) = inner.headless_recordings.get_mut(&self.machine_id) {
            list.retain(|e| e.recording_id != self.recording_id);
            if list.is_empty() {
                inner.headless_recordings.remove(&self.machine_id);
            }
        }
    }
}

/// RAII guard that pauses every active browser and headless `.guac` recording on a machine
/// (including any recording started while the guard is held) and resumes them on drop.
pub struct MachineRecordingPauseGuard {
    inner: Arc<Mutex<ActiveConsolesInner>>,
    machine_id: Uuid,
}

impl Drop for MachineRecordingPauseGuard {
    fn drop(&mut self) {
        let mut inner = crate::lock_unpoison(&self.inner);
        let remaining = match inner.pause_counts.get_mut(&self.machine_id) {
            Some(count) if *count > 1 => {
                *count -= 1;
                *count
            }
            Some(_) => {
                inner.pause_counts.remove(&self.machine_id);
                0
            }
            None => 0,
        };
        if remaining == 0 {
            inner.set_all_paused(self.machine_id, false);
        }
    }
}

impl ActiveConsoles {
    /// Register an active console session; removed automatically when the returned guard drops.
    pub fn register(&self, entry: LiveConsoleEntry) -> ActiveConsoleGuard {
        self.register_with_recording_control(entry, None)
    }

    /// Register an active console session together with its optional [`RecordingControl`] handle
    /// so secret injection can atomically blank active recordings on the same machine.
    pub fn register_with_recording_control(
        &self,
        entry: LiveConsoleEntry,
        recording_control: Option<RecordingControl>,
    ) -> ActiveConsoleGuard {
        let machine_id = entry.machine_id;
        let session_id = entry.session_id;
        let mut inner = crate::lock_unpoison(&self.inner);
        if inner.is_paused(machine_id)
            && let Some(ctrl) = &recording_control
        {
            ctrl.pause();
        }
        inner
            .by_machine
            .entry(machine_id)
            .or_default()
            .push(StoredConsoleEntry {
                entry,
                recording_control,
            });
        ActiveConsoleGuard {
            inner: self.inner.clone(),
            machine_id,
            session_id,
        }
    }

    /// Register a headless background `.guac` recording for `machine_id` so it participates in
    /// secret-typing pause blanking, deletion protection, and trajectory `guac_offset_ms` sync.
    pub fn register_headless_recording(
        &self,
        machine_id: Uuid,
        recording_id: Uuid,
        control: RecordingControl,
    ) -> ActiveHeadlessRecordingGuard {
        let mut inner = crate::lock_unpoison(&self.inner);
        if inner.is_paused(machine_id) {
            control.pause();
        }
        inner
            .headless_recordings
            .entry(machine_id)
            .or_default()
            .push(HeadlessRecordingEntry {
                recording_id,
                control,
            });
        ActiveHeadlessRecordingGuard {
            inner: self.inner.clone(),
            machine_id,
            recording_id,
        }
    }

    /// Atomically pause every active browser and headless `.guac` recording on `machine_id`
    /// until the returned [`MachineRecordingPauseGuard`] is dropped.
    ///
    /// Nested or concurrent guards are reference-counted so recordings remain paused until the
    /// final guard drops. Any new recording registered while a guard is held starts paused.
    #[must_use]
    pub fn pause_recordings(&self, machine_id: Uuid) -> MachineRecordingPauseGuard {
        let mut inner = crate::lock_unpoison(&self.inner);
        let count = inner.pause_counts.entry(machine_id).or_insert(0);
        *count += 1;
        inner.set_all_paused(machine_id, true);
        MachineRecordingPauseGuard {
            inner: self.inner.clone(),
            machine_id,
        }
    }

    /// Whether recordings on `machine_id` are currently paused by a [`MachineRecordingPauseGuard`].
    #[must_use]
    pub fn is_recording_paused(&self, machine_id: Uuid) -> bool {
        let inner = crate::lock_unpoison(&self.inner);
        inner.is_paused(machine_id)
    }

    /// Count active browser consoles and headless recordings targeting any machine in `machine_ids`.
    #[must_use]
    pub fn active_count_for_machines(&self, machine_ids: &[Uuid]) -> usize {
        let inner = crate::lock_unpoison(&self.inner);
        machine_ids
            .iter()
            .map(|id| {
                let consoles = inner.by_machine.get(id).map_or(0, Vec::len);
                let headless = inner.headless_recordings.get(id).map_or(0, Vec::len);
                consoles + headless
            })
            .sum()
    }

    /// Return `(recording_id, elapsed_ms)` for an active recording on `machine_id`, preferring an
    /// active headless recording and falling back to a recorded browser console session.
    #[must_use]
    pub fn active_recording_for(&self, machine_id: Uuid) -> Option<(Uuid, u64)> {
        let inner = crate::lock_unpoison(&self.inner);
        if let Some(headless) = inner
            .headless_recordings
            .get(&machine_id)
            .and_then(|list| list.last())
        {
            return Some((headless.recording_id, headless.control.elapsed_ms()));
        }
        inner.by_machine.get(&machine_id).and_then(|list| {
            list.iter().rev().find_map(|item| {
                let rec_id = item.entry.recording_id?;
                let elapsed = item
                    .recording_control
                    .as_ref()
                    .map_or(0, RecordingControl::elapsed_ms);
                Some((rec_id, elapsed))
            })
        })
    }

    /// Find an active `guacd` connection id on `target_id` (machine id or build job id)
    /// that a read-only viewer can join.
    ///
    /// Prefers an active interactive session first (so watchers share the operator's live
    /// VNC/RDP session without disconnecting them), then falls back to any active session.
    /// If `requested` is `Some`, only sessions matching that protocol are considered.
    pub fn joinable_connection(
        &self,
        target_id: Uuid,
        requested: Option<ConsoleProtocol>,
    ) -> Option<(String, ConsoleProtocol)> {
        let inner = crate::lock_unpoison(&self.inner);
        let list = inner.by_machine.get(&target_id)?;
        let matches_proto = |e: &&StoredConsoleEntry| {
            !e.entry.guacd_connection_id.is_empty()
                && requested.is_none_or(|want| e.entry.protocol == want)
        };
        list.iter()
            .filter(matches_proto)
            .find(|e| !e.entry.read_only)
            .or_else(|| list.iter().find(matches_proto))
            .map(|e| (e.entry.guacd_connection_id.clone(), e.entry.protocol))
    }

    /// Snapshot of all active console sessions on `machine_id`, for `Machine::active_consoles`.
    pub fn sessions_for(&self, machine_id: Uuid) -> Vec<ActiveConsoleSession> {
        let inner = crate::lock_unpoison(&self.inner);
        inner
            .by_machine
            .get(&machine_id)
            .map(|list| list.iter().map(|s| s.entry.to_api()).collect())
            .unwrap_or_default()
    }

    /// Total active viewers (interactive + read-only) on `machine_id`.
    pub fn viewer_count(&self, machine_id: Uuid) -> usize {
        let inner = crate::lock_unpoison(&self.inner);
        inner.by_machine.get(&machine_id).map_or(0, Vec::len)
    }

    /// Whether `recording_id` is currently being written by an active browser or headless session.
    pub fn is_recording_active(&self, recording_id: Uuid) -> bool {
        let inner = crate::lock_unpoison(&self.inner);
        let in_browser = inner
            .by_machine
            .values()
            .flatten()
            .any(|e| e.entry.recording_id == Some(recording_id));
        let in_headless = inner
            .headless_recordings
            .values()
            .flatten()
            .any(|e| e.recording_id == recording_id);
        in_browser || in_headless
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::{ConsoleProtocol, ConsoleScope};

    fn ticket() -> Ticket {
        Ticket {
            user_id: Uuid::new_v4(),
            target: TicketTarget::Machine(Uuid::new_v4()),
            node_id: "local".into(),
            backend_ref: "tl-test-vm".into(),
            endpoint: ConsoleEndpoint {
                protocol: ConsoleProtocol::Vnc,
                scope: ConsoleScope::HostLoopback,
                host: "127.0.0.1".into(),
                port: 5900,
                password: None,
                username: None,
            },
            client: ClientInfo::default(),
            read_only: false,
            join_target: None,
            record: false,
            recording_id: None,
        }
    }

    #[test]
    fn single_use() {
        let store = ConsoleTickets::default();
        let t = ticket();
        let token = store.issue(t.clone());
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(store.redeem(&token).unwrap().target, t.target);
        assert_eq!(store.redeem(&token).unwrap_err(), RedeemError::Unknown);
        assert_eq!(store.redeem("nope").unwrap_err(), RedeemError::Unknown);
        assert!(store.is_empty());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous unit test verifying short Instant TTL expiration"
    )]
    fn expires() {
        let store = ConsoleTickets::with_ttl(Duration::from_millis(20));
        let a = store.issue(ticket());
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(store.redeem(&a).unwrap_err(), RedeemError::Expired);
        // Expired tickets are swept on the next issue.
        let _ = store.issue(ticket());
        std::thread::sleep(Duration::from_millis(30));
        let _ = store.issue(ticket());
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn tokens_differ() {
        let store = ConsoleTickets::default();
        let a = store.issue(ticket());
        let b = store.issue(ticket());
        assert_ne!(a, b);
    }

    #[test]
    fn active_consoles_tracks_viewers_and_prefers_interactive_for_join() {
        let active = ActiveConsoles::default();
        let mid = Uuid::new_v4();
        let rec_id = Uuid::new_v4();

        let g1 = active.register(LiveConsoleEntry {
            session_id: Uuid::new_v4(),
            machine_id: mid,
            user_login: "bob@example.com".into(),
            guacd_connection_id: "$watcher".into(),
            protocol: ConsoleProtocol::Vnc,
            read_only: true,
            recording_id: None,
            started_at: crate::db::now(),
        });
        assert_eq!(active.viewer_count(mid), 1);
        assert_eq!(
            active.joinable_connection(mid, None),
            Some(("$watcher".into(), ConsoleProtocol::Vnc))
        );

        let g2 = active.register(LiveConsoleEntry {
            session_id: Uuid::new_v4(),
            machine_id: mid,
            user_login: "alice@example.com".into(),
            guacd_connection_id: "$primary".into(),
            protocol: ConsoleProtocol::Rdp,
            read_only: false,
            recording_id: Some(rec_id),
            started_at: crate::db::now(),
        });
        assert_eq!(active.viewer_count(mid), 2);
        assert!(active.is_recording_active(rec_id));
        // Prefers the interactive session when no protocol was requested.
        assert_eq!(
            active.joinable_connection(mid, None),
            Some(("$primary".into(), ConsoleProtocol::Rdp))
        );
        // Respects explicit protocol filter.
        assert_eq!(
            active.joinable_connection(mid, Some(ConsoleProtocol::Vnc)),
            Some(("$watcher".into(), ConsoleProtocol::Vnc))
        );

        drop(g2);
        assert!(!active.is_recording_active(rec_id));
        assert_eq!(active.viewer_count(mid), 1);
        drop(g1);
        assert_eq!(active.viewer_count(mid), 0);
        assert!(active.sessions_for(mid).is_empty());
    }

    #[test]
    fn pause_recordings_blanks_browser_and_headless_and_is_ref_counted() {
        let active = ActiveConsoles::default();
        let mid = Uuid::new_v4();
        let other_mid = Uuid::new_v4();

        let browser_rec_id = Uuid::new_v4();
        let browser_ctrl = RecordingControl::new();
        let _browser_guard = active.register_with_recording_control(
            LiveConsoleEntry {
                session_id: Uuid::new_v4(),
                machine_id: mid,
                user_login: "alice@example.com".into(),
                guacd_connection_id: "$b".into(),
                protocol: ConsoleProtocol::Vnc,
                read_only: false,
                recording_id: Some(browser_rec_id),
                started_at: crate::db::now(),
            },
            Some(browser_ctrl.clone()),
        );

        let headless_rec_id = Uuid::new_v4();
        let headless_ctrl = RecordingControl::new();
        let headless_guard =
            active.register_headless_recording(mid, headless_rec_id, headless_ctrl.clone());

        let other_ctrl = RecordingControl::new();
        let _other_guard =
            active.register_headless_recording(other_mid, Uuid::new_v4(), other_ctrl.clone());

        assert!(active.is_recording_active(browser_rec_id));
        assert!(active.is_recording_active(headless_rec_id));
        // Prefers headless recording for active_recording_for.
        assert_eq!(
            active.active_recording_for(mid).map(|(id, _)| id),
            Some(headless_rec_id)
        );
        assert!(!browser_ctrl.is_paused());
        assert!(!headless_ctrl.is_paused());

        // First pause guard blanks both browser & headless recordings on `mid` only.
        let p1 = active.pause_recordings(mid);
        assert!(active.is_recording_paused(mid));
        assert!(browser_ctrl.is_paused());
        assert!(headless_ctrl.is_paused());
        assert!(!other_ctrl.is_paused());

        // A recording registered while paused starts paused immediately.
        let late_ctrl = RecordingControl::new();
        let _late_guard =
            active.register_headless_recording(mid, Uuid::new_v4(), late_ctrl.clone());
        assert!(late_ctrl.is_paused());

        // Nested pause guard keeps recordings paused until both guards drop.
        let p2 = active.pause_recordings(mid);
        drop(p1);
        assert!(active.is_recording_paused(mid));
        assert!(browser_ctrl.is_paused());
        assert!(headless_ctrl.is_paused());
        assert!(late_ctrl.is_paused());

        drop(p2);
        assert!(!active.is_recording_paused(mid));
        assert!(!browser_ctrl.is_paused());
        assert!(!headless_ctrl.is_paused());
        assert!(!late_ctrl.is_paused());

        drop(headless_guard);
        assert!(!active.is_recording_active(headless_rec_id));
    }
}
