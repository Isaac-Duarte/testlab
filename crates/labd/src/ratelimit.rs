//! In-memory token-bucket rate limiter for auth failures and expensive mutations.
//!
//! Zero external crates: uses a bounded `Mutex<HashMap<String, Bucket>>` with periodic
//! eviction, matching [`crate::console::ConsoleTickets`].

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

/// Maximum distinct buckets tracked before evicting expired/oldest entries.
const MAX_BUCKETS: usize = 4096;

#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

/// Simple token-bucket rate limiter with fixed capacity and steady refill rate.
#[derive(Debug)]
pub struct RateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl RateLimiter {
    /// Construct a limiter allowing `capacity` bursts refilling over `window`.
    pub fn new(capacity: u32, window: Duration) -> Self {
        let cap = f64::from(capacity.max(1));
        let secs = window.as_secs_f64().max(1.0);
        Self {
            capacity: cap,
            refill_per_sec: cap / secs,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Consume 1 token for `key`. Returns `Ok(())` if allowed, or `Err(retry_after_secs)` if limited.
    pub fn check(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut map = crate::lock_unpoison(&self.buckets);
        if map.len() >= MAX_BUCKETS {
            // Evict buckets that have been idle long enough to be full again.
            let full_idle = Duration::from_secs_f64(self.capacity / self.refill_per_sec);
            map.retain(|_, b| now.saturating_duration_since(b.last_refill) < full_idle);
            if map.len() >= MAX_BUCKETS
                && let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, b)| b.last_refill)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        let b = map.entry(key.to_owned()).or_insert_with(|| Bucket {
            tokens: self.capacity,
            last_refill: now,
        });
        let elapsed = now.saturating_duration_since(b.last_refill).as_secs_f64();
        b.tokens = (b.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        b.last_refill = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Ok(())
        } else {
            let needed = 1.0 - b.tokens;
            let retry = (needed / self.refill_per_sec).ceil().max(1.0) as u64;
            Err(retry)
        }
    }

    /// Check whether `key` currently has at least 1 token without consuming one.
    pub fn is_limited(&self, key: &str) -> Option<u64> {
        let now = Instant::now();
        let map = crate::lock_unpoison(&self.buckets);
        let b = map.get(key)?;
        let elapsed = now.saturating_duration_since(b.last_refill).as_secs_f64();
        let avail = (b.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        if avail >= 1.0 {
            None
        } else {
            let needed = 1.0 - avail;
            Some((needed / self.refill_per_sec).ceil().max(1.0) as u64)
        }
    }
}

/// Collection of rate limiters owned by [`crate::state::AppState`].
#[derive(Debug)]
pub struct RateLimiters {
    /// Auth failures (`401`) per client IP: 10 failures / 60s.
    pub auth_failures: RateLimiter,
    /// `POST /api/machines` & `/api/machines/batch` per actor: 20 / 60s.
    pub machine_create: RateLimiter,
    /// `POST /api/machines/{id}/exec` per actor: 60 / 60s.
    pub guest_exec: RateLimiter,
}

impl Default for RateLimiters {
    fn default() -> Self {
        Self {
            auth_failures: RateLimiter::new(10, Duration::from_secs(60)),
            machine_create: RateLimiter::new(20, Duration::from_secs(60)),
            guest_exec: RateLimiter::new(60, Duration::from_secs(60)),
        }
    }
}

/// Resolve the client IP for rate limiting / logging only.
///
/// Trusts `CF-Connecting-IP` ONLY when the TCP peer is loopback (i.e. `cloudflared` on the
/// same host). Never used for authentication.
pub fn client_ip_key(peer: Option<SocketAddr>, headers: &HeaderMap) -> String {
    if let Some(p) = peer {
        let ip = p.ip().to_canonical();
        if ip.is_loopback()
            && let Some(cf_ip) = headers
                .get("cf-connecting-ip")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            return cf_ip.to_owned();
        }
        return ip.to_string();
    }
    "local".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_limits_after_burst() {
        let rl = RateLimiter::new(3, Duration::from_secs(60));
        assert!(rl.check("1.2.3.4").is_ok());
        assert!(rl.check("1.2.3.4").is_ok());
        assert!(rl.check("1.2.3.4").is_ok());
        assert!(rl.check("1.2.3.4").is_err());
        assert!(rl.is_limited("1.2.3.4").is_some());
        // Different IP is independent.
        assert!(rl.check("5.6.7.8").is_ok());
    }

    #[test]
    fn cf_connecting_ip_only_trusted_from_loopback() {
        let mut h = HeaderMap::new();
        h.insert("cf-connecting-ip", "203.0.113.9".parse().unwrap());
        assert_eq!(
            client_ip_key(Some("127.0.0.1:1234".parse().unwrap()), &h),
            "203.0.113.9"
        );
        assert_eq!(
            client_ip_key(Some("198.51.100.7:1234".parse().unwrap()), &h),
            "198.51.100.7"
        );
    }
}
