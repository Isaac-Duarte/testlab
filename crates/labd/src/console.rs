//! Console tickets: the single-use tokens `POST /api/machines/{id}/console` hands out and
//! `GET /api/console/ws` redeems. In memory only (a labd restart just means "open the
//! console again"), each bound to one user, one machine and one endpoint, valid 60 s.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use lab_core::ConsoleEndpoint;
use lab_guac::ClientInfo;
use uuid::Uuid;

pub const TICKET_TTL: Duration = Duration::from_secs(60);
/// Unredeemed tickets kept at most (a runaway client can't grow the map without bound).
const MAX_TICKETS: usize = 10_000;

#[derive(Debug, Clone)]
pub struct Ticket {
    pub user_id: Uuid,
    pub machine_id: Uuid,
    pub endpoint: ConsoleEndpoint,
    pub client: ClientInfo,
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

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::{ConsoleProtocol, ConsoleScope};

    fn ticket() -> Ticket {
        Ticket {
            user_id: Uuid::new_v4(),
            machine_id: Uuid::new_v4(),
            endpoint: ConsoleEndpoint {
                protocol: ConsoleProtocol::Vnc,
                scope: ConsoleScope::HostLoopback,
                host: "127.0.0.1".into(),
                port: 5900,
                password: None,
                username: None,
            },
            client: ClientInfo::default(),
        }
    }

    #[test]
    fn single_use() {
        let store = ConsoleTickets::default();
        let t = ticket();
        let token = store.issue(t.clone());
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(store.redeem(&token).unwrap().machine_id, t.machine_id);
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
}
