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
use lab_guac::ClientInfo;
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

/// Tracks active console sessions per machine in memory.
#[derive(Clone, Default)]
pub struct ActiveConsoles {
    by_machine: Arc<Mutex<HashMap<Uuid, Vec<LiveConsoleEntry>>>>,
}

/// RAII guard that removes a console session from [`ActiveConsoles`] on drop.
pub struct ActiveConsoleGuard {
    by_machine: Arc<Mutex<HashMap<Uuid, Vec<LiveConsoleEntry>>>>,
    machine_id: Uuid,
    session_id: Uuid,
}

impl Drop for ActiveConsoleGuard {
    fn drop(&mut self) {
        let mut map = crate::lock_unpoison(&self.by_machine);
        if let Some(list) = map.get_mut(&self.machine_id) {
            list.retain(|e| e.session_id != self.session_id);
            if list.is_empty() {
                map.remove(&self.machine_id);
            }
        }
    }
}

impl ActiveConsoles {
    /// Register an active console session; removed automatically when the returned guard drops.
    pub fn register(&self, entry: LiveConsoleEntry) -> ActiveConsoleGuard {
        let machine_id = entry.machine_id;
        let session_id = entry.session_id;
        let mut map = crate::lock_unpoison(&self.by_machine);
        map.entry(machine_id).or_default().push(entry);
        ActiveConsoleGuard {
            by_machine: self.by_machine.clone(),
            machine_id,
            session_id,
        }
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
        let map = crate::lock_unpoison(&self.by_machine);
        let list = map.get(&target_id)?;
        let matches_proto = |e: &&LiveConsoleEntry| {
            !e.guacd_connection_id.is_empty() && requested.is_none_or(|want| e.protocol == want)
        };
        list.iter()
            .filter(matches_proto)
            .find(|e| !e.read_only)
            .or_else(|| list.iter().find(matches_proto))
            .map(|e| (e.guacd_connection_id.clone(), e.protocol))
    }

    /// Snapshot of all active console sessions on `machine_id`, for `Machine::active_consoles`.
    pub fn sessions_for(&self, machine_id: Uuid) -> Vec<ActiveConsoleSession> {
        let map = crate::lock_unpoison(&self.by_machine);
        map.get(&machine_id)
            .map(|list| list.iter().map(LiveConsoleEntry::to_api).collect())
            .unwrap_or_default()
    }

    /// Total active viewers (interactive + read-only) on `machine_id`.
    pub fn viewer_count(&self, machine_id: Uuid) -> usize {
        let map = crate::lock_unpoison(&self.by_machine);
        map.get(&machine_id).map_or(0, Vec::len)
    }

    /// Whether `recording_id` is currently being written by an active console session.
    pub fn is_recording_active(&self, recording_id: Uuid) -> bool {
        let map = crate::lock_unpoison(&self.by_machine);
        map.values()
            .flatten()
            .any(|e| e.recording_id == Some(recording_id))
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
}
