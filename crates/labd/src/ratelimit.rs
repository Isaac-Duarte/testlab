//! In-memory token-bucket rate limiter for auth failures and expensive mutations.
//!
//! Zero external crates: uses a bounded `Mutex<HashMap<String, Bucket>>` with periodic
//! eviction, matching [`crate::console::ConsoleTickets`].

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use ipnet::IpNet;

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

    /// Clear any accumulated penalty bucket for `key` (e.g. after successful authentication).
    pub fn reset(&self, key: &str) {
        crate::lock_unpoison(&self.buckets).remove(key);
    }
}

/// Collection of rate limiters owned by [`crate::state::AppState`].
#[derive(Debug)]
pub struct RateLimiters {
    /// Auth failures (`401`) per client IP: 10 failures / 60s.
    pub auth_failures: RateLimiter,
    /// Local login failures per client IP: 10 / 60s.
    pub login_ip: RateLimiter,
    /// Local login failures per account email: 5 / 300s.
    pub login_account: RateLimiter,
    /// TOTP verification failures per client IP: 10 / 60s.
    pub totp_ip: RateLimiter,
    /// TOTP brute-force lockout per account: 5 failures / 900s (15 min lockout).
    pub totp_account: RateLimiter,
    /// `POST /api/machines`, `/api/machines/batch`, and `/api/machines/{id}/clone` per actor: 20 / 60s.
    pub machine_create: RateLimiter,
    /// `POST /api/machines/{id}/{exec,unlock}` per actor: 60 / 60s.
    pub guest_exec: RateLimiter,
    /// High-frequency guest CUA input & observation `POST` endpoints per actor: 300 / 60s.
    pub guest_input: RateLimiter,
}

impl Default for RateLimiters {
    fn default() -> Self {
        Self {
            auth_failures: RateLimiter::new(10, Duration::from_secs(60)),
            login_ip: RateLimiter::new(10, Duration::from_secs(60)),
            login_account: RateLimiter::new(5, Duration::from_secs(300)),
            totp_ip: RateLimiter::new(10, Duration::from_secs(60)),
            totp_account: RateLimiter::new(5, Duration::from_mins(15)),
            machine_create: RateLimiter::new(20, Duration::from_secs(60)),
            guest_exec: RateLimiter::new(60, Duration::from_secs(60)),
            guest_input: RateLimiter::new(300, Duration::from_secs(60)),
        }
    }
}

/// Canonicalize IPv4-mapped IPv6 CIDRs (`::ffff:a.b.c.d/96..=128`) into their IPv4 [`IpNet`]
/// equivalents so [`is_trusted_proxy`] (which canonicalizes peer IPs via `to_canonical()`) matches
/// them identically to IPv4 CIDRs.
fn canonicalize_net(net: IpNet) -> IpNet {
    match net {
        IpNet::V6(v6) if v6.prefix_len() >= 96 => {
            if let Some(v4_addr) = v6.addr().to_ipv4_mapped() {
                let v4_prefix = v6.prefix_len() - 96;
                if let Ok(v4_net) = ipnet::Ipv4Net::new(v4_addr, v4_prefix) {
                    return IpNet::V4(v4_net);
                }
            }
            IpNet::V6(v6)
        }
        other => other,
    }
}

/// Parse configured `trusted_proxies` CIDRs or single IPs into [`IpNet`] prefixes.
pub fn parse_trusted_proxies(raw: &[String]) -> Result<Vec<IpNet>, String> {
    let mut nets = Vec::with_capacity(raw.len());
    for entry in raw {
        let s = entry.trim();
        if s.is_empty() {
            continue;
        }
        if let Ok(net) = IpNet::from_str(s) {
            nets.push(canonicalize_net(net));
        } else if let Ok(ip) = IpAddr::from_str(s) {
            nets.push(IpNet::from(ip.to_canonical()));
        } else {
            return Err(format!(
                "invalid trusted proxy CIDR/IP {s:?} (expected e.g. 127.0.0.0/8 or 172.16.0.0/12)"
            ));
        }
    }
    Ok(nets)
}

/// Returns `true` if `ip` (after IPv4-mapped canonicalization) falls inside any `trusted_proxies` CIDR.
#[must_use]
pub fn is_trusted_proxy(ip: IpAddr, trusted_proxies: &[IpNet]) -> bool {
    let canon = ip.to_canonical();
    trusted_proxies.iter().any(|net| net.contains(&canon))
}

/// Extract the rightmost untrusted IP hop from `X-Forwarded-For` headers.
///
/// Walks all `X-Forwarded-For` hops from right to left (closest to `labd` first), skipping hops
/// that belong to `trusted_proxies`. Returns the first untrusted valid IP, stopping immediately
/// on malformed tokens so spoofed leftmost values are never trusted.
#[must_use]
pub fn rightmost_untrusted_xff(headers: &HeaderMap, trusted_proxies: &[IpNet]) -> Option<IpAddr> {
    let mut hops: Vec<&str> = Vec::new();
    for val in headers.get_all("x-forwarded-for") {
        if let Ok(s) = val.to_str() {
            for part in s.split(',') {
                let p = part.trim();
                if !p.is_empty() {
                    hops.push(p);
                }
            }
        }
    }
    let mut last_valid: Option<IpAddr> = None;
    for raw in hops.into_iter().rev() {
        let Ok(ip) = IpAddr::from_str(raw).map(|ip| ip.to_canonical()) else {
            // Stop walking on malformed hop; never fall through to spoofed leftmost values.
            return last_valid;
        };
        if !is_trusted_proxy(ip, trusted_proxies) {
            return Some(ip);
        }
        last_valid = Some(ip);
    }
    last_valid
}

/// Resolve the client IP for rate limiting and security logging using `trusted_proxies`.
///
/// - Untrusted TCP peers always resolve directly to the peer IP (headers are ignored).
/// - `CF-Connecting-IP` is honored **only** when `trust_cf_connecting_ip` is `true` (i.e.
///   `[auth.cloudflare_access]` is enabled) AND the TCP peer is in `trusted_proxies`.
/// - Otherwise, when the TCP peer is in `trusted_proxies`, extracts the rightmost untrusted hop
///   from `X-Forwarded-For`, falling back to the peer IP.
#[must_use]
pub fn resolve_client_ip(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    trusted_proxies: &[IpNet],
    trust_cf_connecting_ip: bool,
) -> String {
    let Some(p) = peer else {
        return "local".to_owned();
    };
    let peer_ip = p.ip().to_canonical();
    if !is_trusted_proxy(peer_ip, trusted_proxies) {
        return peer_ip.to_string();
    }
    if trust_cf_connecting_ip
        && let Some(cf_ip) = headers
            .get("cf-connecting-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .and_then(|s| IpAddr::from_str(s).ok())
            .map(|ip| ip.to_canonical())
    {
        return cf_ip.to_string();
    }
    if let Some(xff_ip) = rightmost_untrusted_xff(headers, trusted_proxies) {
        return xff_ip.to_string();
    }
    peer_ip.to_string()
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

    #[test]
    fn parse_trusted_proxies_canonicalizes_ipv4_mapped_v6_cidrs() {
        let nets = parse_trusted_proxies(&["::ffff:127.0.0.0/104".to_owned()]).unwrap();
        assert!(is_trusted_proxy(
            IpAddr::from_str("127.0.0.42").unwrap(),
            &nets
        ));
        assert!(is_trusted_proxy(
            IpAddr::from_str("::ffff:127.0.0.42").unwrap(),
            &nets
        ));
        assert!(!is_trusted_proxy(
            IpAddr::from_str("10.0.0.1").unwrap(),
            &nets
        ));
    }
}
