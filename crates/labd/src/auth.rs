//! Authentication = Tailscale identity.
//!
//! For each request we find the client IP (the TCP peer, or the `X-Forwarded-For` client
//! when the peer is a trusted proxy such as Caddy on loopback), ask tailscaled's LocalAPI
//! `whois` who owns that tailnet address, and upsert that login as a labd user.
//! The lookup is behind [`IdentityResolver`] so tests and dev mode can inject identities.
//!
//! Behind `tailscale serve` (the recommended deployment, see deploy/README.md) this needs no
//! special handling: tailscaled connects from loopback and *sets* (replaces, never appends)
//! `X-Forwarded-For` to the client's tailnet IP, so the whois above sees the real device.
//! The `Tailscale-User-Login`/`-Name` headers it also sends are deliberately ignored: any
//! local process can connect to loopback and send them, and they add nothing whois doesn't
//! already give us. A local process can forge `X-Forwarded-For` too, but only to claim a
//! tailnet IP; whois still decides who owns it.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::{HeaderMap, StatusCode, request::Parts};
use axum::middleware::Next;
use axum::response::Response;
use lab_core::{LabError, LabResult, Role, User};
use serde::Deserialize;

use crate::db;
use crate::error::AppError;
use crate::state::AppState;

/// Who is making a request, as reported by the identity source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub login: String,
    pub display_name: String,
}

/// Turns a request (peer address + headers) into an identity, or `None` = unauthenticated.
#[async_trait]
pub trait IdentityResolver: Send + Sync {
    async fn identify(
        &self,
        peer: Option<SocketAddr>,
        headers: &HeaderMap,
    ) -> LabResult<Option<Identity>>;
}

/// DEV ONLY: every request is this user.
pub struct DevIdentity(pub Identity);

impl DevIdentity {
    pub fn new(login: &str) -> Self {
        let login = login.trim().to_lowercase();
        let display = login.split('@').next().unwrap_or(&login).to_owned();
        Self(Identity {
            login,
            display_name: display,
        })
    }
}

#[async_trait]
impl IdentityResolver for DevIdentity {
    async fn identify(&self, _: Option<SocketAddr>, _: &HeaderMap) -> LabResult<Option<Identity>> {
        Ok(Some(self.0.clone()))
    }
}

/// The real thing: tailscaled LocalAPI whois over its unix socket, cached ~60s per IP.
pub struct TailscaleIdentity {
    socket: PathBuf,
    trusted_proxies: Vec<IpAddr>,
    cache: Mutex<HashMap<IpAddr, (Instant, Option<Identity>)>>,
}

const POSITIVE_TTL: Duration = Duration::from_secs(60);
const NEGATIVE_TTL: Duration = Duration::from_secs(10);

impl TailscaleIdentity {
    pub fn new(socket: PathBuf, trusted_proxies: Vec<IpAddr>) -> Self {
        Self {
            socket,
            trusted_proxies,
            cache: Mutex::new(HashMap::new()),
        }
    }

    async fn whois(&self, addr: &str) -> LabResult<Option<Identity>> {
        let unreachable = |e: &dyn std::fmt::Display| {
            tracing::warn!(error = %e, socket = %self.socket.display(), "tailscale whois failed");
            LabError::backend(
                "Couldn't ask Tailscale who you are",
                Some("Check that tailscaled is running on the host (`tailscale status`)."),
            )
        };
        let client = reqwest::Client::builder()
            .unix_socket(self.socket.clone())
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|e| unreachable(&e))?;
        let resp = client
            .get("http://local-tailscaled.sock/localapi/v0/whois")
            .query(&[("addr", addr)])
            .send()
            .await
            .map_err(|e| unreachable(&e))?;
        let status = resp.status();
        let body = resp.bytes().await.map_err(|e| unreachable(&e))?;
        if status != StatusCode::OK {
            // 404 etc: not a tailnet peer (or tailscaled doesn't know it).
            tracing::debug!(%status, addr, "whois: no identity");
            return Ok(None);
        }
        parse_whois(&body).map_err(|e| unreachable(&e))
    }
}

#[async_trait]
impl IdentityResolver for TailscaleIdentity {
    async fn identify(
        &self,
        peer: Option<SocketAddr>,
        headers: &HeaderMap,
    ) -> LabResult<Option<Identity>> {
        let Some(peer) = peer else { return Ok(None) };
        let (ip, port) = client_addr(peer, headers, &self.trusted_proxies);
        if let Some((at, id)) = crate::lock_unpoison(&self.cache).get(&ip).cloned() {
            let ttl = if id.is_some() {
                POSITIVE_TTL
            } else {
                NEGATIVE_TTL
            };
            if at.elapsed() < ttl {
                return Ok(id);
            }
        }
        // Behind a proxy we don't know the client's source port; tailscaled looks peers up by
        // IP first, so port 0 works.
        let addr = SocketAddr::new(ip, port.unwrap_or(0)).to_string();
        let id = self.whois(&addr).await?;
        let mut cache = crate::lock_unpoison(&self.cache);
        cache.retain(|_, (at, _)| at.elapsed() < POSITIVE_TTL);
        cache.insert(ip, (Instant::now(), id.clone()));
        Ok(id)
    }
}

#[derive(Deserialize)]
struct WhoIs {
    #[serde(rename = "UserProfile")]
    user_profile: Option<UserProfile>,
}

#[derive(Deserialize)]
struct UserProfile {
    #[serde(rename = "LoginName", default)]
    login_name: String,
    #[serde(rename = "DisplayName", default)]
    display_name: String,
}

/// Parse a LocalAPI whois response. Tagged devices (no human owner) don't count as users.
pub fn parse_whois(body: &[u8]) -> Result<Option<Identity>, serde_json::Error> {
    let w: WhoIs = serde_json::from_slice(body)?;
    Ok(w.user_profile.and_then(|p| {
        let login = p.login_name.trim().to_lowercase();
        if login.is_empty() || login == "tagged-devices" {
            return None;
        }
        let display_name = if p.display_name.trim().is_empty() {
            login.split('@').next().unwrap_or(&login).to_owned()
        } else {
            p.display_name.trim().to_owned()
        };
        Some(Identity {
            login,
            display_name,
        })
    }))
}

/// The client address: the TCP peer, unless the peer is a trusted proxy, in which case the
/// right-most `X-Forwarded-For` entry that isn't itself a trusted proxy.
pub fn client_addr(
    peer: SocketAddr,
    headers: &HeaderMap,
    trusted: &[IpAddr],
) -> (IpAddr, Option<u16>) {
    let peer_ip = peer.ip().to_canonical();
    if trusted.iter().any(|t| t.to_canonical() == peer_ip) {
        let forwarded = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .filter_map(|s| s.parse::<IpAddr>().ok())
            .map(|ip| ip.to_canonical())
            .collect::<Vec<_>>();
        if let Some(ip) = forwarded
            .iter()
            .rev()
            .find(|ip| !trusted.iter().any(|t| t.to_canonical() == **ip))
        {
            return (*ip, None);
        }
    }
    (peer_ip, Some(peer.port()))
}

/// The authenticated user, put in request extensions by [`require_user`].
#[derive(Debug, Clone)]
pub struct CurrentUser(pub User);

impl CurrentUser {
    pub fn is_admin(&self) -> bool {
        self.0.role == Role::Admin
    }
    pub fn require_admin(&self) -> LabResult<()> {
        if self.is_admin() {
            Ok(())
        } else {
            Err(LabError::forbidden(
                "Only admins can do that",
                Some("Ask an admin for access."),
            ))
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for CurrentUser {
    type Rejection = AppError;
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "FromRequestParts trait requires an async signature"
    )]
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, AppError> {
        parts
            .extensions
            .get::<Self>()
            .cloned()
            .ok_or_else(AppError::unauthenticated)
    }
}

/// Middleware for every protected `/api` route.
pub async fn require_user(
    State(st): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, AppError> {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let Some(id) = st.auth.identify(peer, req.headers()).await? else {
        return Err(AppError::unauthenticated());
    };
    let (user, created) = db::upsert_user(&st.db, &id.login, &id.display_name).await?;
    if created && user.role == Role::Admin {
        // The very first user: adopt existing backend VMs now (they need an admin owner),
        // so they're already listed on this person's first page load.
        tracing::info!(login = %user.login, "first user signed in; made admin");
        if let Err(e) = crate::reconciler::reconcile_once(&st).await {
            tracing::warn!(error = %e, "initial reconcile failed");
        }
    }
    req.extensions_mut().insert(CurrentUser(user));
    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whois_parsing() {
        let body = br#"{"Node":{"ID":1},"UserProfile":{"ID":7,"LoginName":"Alice@Example.com","DisplayName":"Alice A","ProfilePicURL":""}}"#;
        assert_eq!(
            parse_whois(body).unwrap(),
            Some(Identity {
                login: "alice@example.com".into(),
                display_name: "Alice A".into()
            })
        );
        let tagged =
            br#"{"UserProfile":{"LoginName":"tagged-devices","DisplayName":"Tagged Devices"}}"#;
        assert_eq!(parse_whois(tagged).unwrap(), None);
        assert_eq!(parse_whois(b"{}").unwrap(), None);
    }

    #[test]
    fn forwarded_for_only_from_trusted_proxy() {
        let trusted = vec!["127.0.0.1".parse().unwrap()];
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "1.2.3.4, 100.64.0.7".parse().unwrap());
        // From Caddy on loopback: believe the header (right-most untrusted entry).
        let (ip, port) = client_addr("127.0.0.1:5555".parse().unwrap(), &h, &trusted);
        assert_eq!(ip.to_string(), "100.64.0.7");
        assert_eq!(port, None);
        // Directly from a tailnet peer: ignore the (spoofable) header.
        let (ip, port) = client_addr("100.64.0.9:4444".parse().unwrap(), &h, &trusted);
        assert_eq!(ip.to_string(), "100.64.0.9");
        assert_eq!(port, Some(4444));
        // IPv4-mapped IPv6 peers are normalised.
        let (ip, _) = client_addr("[::ffff:127.0.0.1]:1".parse().unwrap(), &h, &trusted);
        assert_eq!(ip.to_string(), "100.64.0.7");
    }

    /// What `tailscale serve --https=7610 http://127.0.0.1:7610` sends: a loopback peer, a
    /// single-entry X-Forwarded-For with the client's tailnet IP (no port), and identity
    /// headers that labd ignores.
    #[test]
    fn tailscale_serve_request_resolves_to_tailnet_client() {
        let trusted: Vec<IpAddr> = vec!["127.0.0.1".parse().unwrap(), "::1".parse().unwrap()];
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "100.86.114.76".parse().unwrap());
        h.insert("x-forwarded-proto", "https".parse().unwrap());
        h.insert(
            "tailscale-user-login",
            "mallory@example.com".parse().unwrap(),
        );
        let (ip, port) = client_addr("127.0.0.1:40122".parse().unwrap(), &h, &trusted);
        assert_eq!(ip.to_string(), "100.86.114.76");
        assert_eq!(port, None);
        // IPv6 tailnet client.
        h.insert("x-forwarded-for", "fd7a:115c:a1e0::1".parse().unwrap());
        let (ip, _) = client_addr("[::1]:40122".parse().unwrap(), &h, &trusted);
        assert_eq!(ip.to_string(), "fd7a:115c:a1e0::1");
        // Identity headers alone (no X-Forwarded-For) leave the loopback peer, which whois
        // doesn't know, so the request stays unauthenticated.
        let mut h = HeaderMap::new();
        h.insert(
            "tailscale-user-login",
            "mallory@example.com".parse().unwrap(),
        );
        let (ip, _) = client_addr("127.0.0.1:40122".parse().unwrap(), &h, &trusted);
        assert!(ip.is_loopback());
    }

    #[tokio::test]
    async fn whois_over_unix_socket_encodes_ipv6_addr() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("tailscaled.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = r#"{"UserProfile":{"LoginName":"alice@example.com","DisplayName":"Alice"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            req
        });
        let t = TailscaleIdentity::new(sock, vec![]);
        let id = t
            .identify(Some("[fd7a::1]:80".parse().unwrap()), &HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(
            id,
            Some(Identity {
                login: "alice@example.com".into(),
                display_name: "Alice".into(),
            })
        );
        let req = srv.await.unwrap();
        assert!(
            req.starts_with("GET /localapi/v0/whois?addr=%5Bfd7a%3A%3A1%5D%3A80 HTTP/1.1\r\n"),
            "{req}"
        );
        assert!(
            req.to_ascii_lowercase()
                .contains("host: local-tailscaled.sock\r\n"),
            "{req}"
        );
    }

    #[tokio::test]
    async fn missing_socket_is_a_backend_error() {
        let t = TailscaleIdentity::new("/nonexistent/tailscaled.sock".into(), vec![]);
        let err = t
            .identify(Some("100.64.0.1:1".parse().unwrap()), &HeaderMap::new())
            .await
            .unwrap_err();
        assert_eq!(err.code(), "backend");
        assert!(err.hint().unwrap().contains("tailscaled"));
    }
}
