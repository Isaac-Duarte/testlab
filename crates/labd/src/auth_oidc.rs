//! Phase 5 generic `OpenID` Connect (OIDC) + PKCE S256 human authentication adapter.
//!
//! Uses `openidconnect` (`default-features = false`) paired with a custom [`Reqwest13HttpClient`]
//! adapter over the workspace's `reqwest 0.13` so zero duplicate `reqwest 0.12` is pulled into
//! `labd`.
//!
//! Flow:
//! 1. `GET /api/auth/oidc/login`: discovers/caches provider metadata, mints PKCE S256 challenge +
//!    CSRF `state` + OIDC `nonce` + `HttpOnly` browser-binding cookie, and redirects to the `IdP`.
//! 2. `GET /api/auth/oidc/callback`: validates `state` and browser-binding cookie in constant time,
//!    exchanges the authorization code with the PKCE verifier, verifies the ID token signature,
//!    issuer, audience, expiry, `nonce`, and optional `at_hash`, enforces email/domain allowlists
//!    and `users.disabled_at`, maps into `users` + `user_sessions`, and sets the session cookie.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue, header};
use cookie::{Cookie, SameSite};
use lab_core::{LabError, LabResult};
use openidconnect::core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata};
use openidconnect::{
    AccessTokenHash, AsyncHttpClient, AuthorizationCode, ClaimsVerificationError, ClientId,
    ClientSecret, CsrfToken, HttpClientError, HttpRequest, HttpResponse, IssuerUrl, Nonce,
    OAuth2TokenResponse as _, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope,
    TokenResponse as _,
};
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use crate::auth::Identity;
use crate::config::OidcConfig;
use crate::db;
use crate::ratelimit::RateLimiter;

/// Discovery metadata cache TTL (24 hours).
const DISCOVERY_CACHE_TTL: Duration = Duration::from_hours(24);
/// Lifetime of an in-flight OIDC authorization state/PKCE/nonce record (10 minutes).
const OIDC_STATE_TTL: Duration = Duration::from_secs(600);
/// Maximum concurrent in-flight OIDC login attempts tracked in memory.
const MAX_OIDC_STATES: usize = 4096;
/// Maximum HTTP response body accepted from OIDC discovery, JWKS, and token endpoints (1 MiB).
const MAX_OIDC_HTTP_BODY_BYTES: usize = 1024 * 1024;
/// Per-IP rate limit burst for `GET /api/auth/oidc/login` (20 login starts / 60s).
const OIDC_LOGIN_RATE_LIMIT_BURST: u32 = 20;
const OIDC_LOGIN_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// Cookie name binding an OIDC `state` parameter to the initiating browser (defeats login CSRF).
pub const SECURE_OIDC_COOKIE_NAME: &str = "__Host-lab_oidc";
/// Plain-HTTP LAN opt-in cookie name for OIDC state binding.
pub const INSECURE_LAN_OIDC_COOKIE_NAME: &str = "lab_oidc";

/// Custom `openidconnect::AsyncHttpClient` adapter backed by workspace `reqwest 0.13`
/// with redirects strictly disabled (`redirect::Policy::none()`) per OIDC SSRF guidance.
#[derive(Clone, Debug)]
pub struct Reqwest13HttpClient {
    client: reqwest::Client,
}

impl Reqwest13HttpClient {
    /// Build a hardened `reqwest 0.13` client for OIDC discovery, JWKS, and token exchange.
    pub fn new() -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(5))
            .user_agent(concat!("labd/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self { client })
    }
}

impl<'c> AsyncHttpClient<'c> for Reqwest13HttpClient {
    type Error = HttpClientError<reqwest::Error>;
    type Future =
        Pin<Box<dyn Future<Output = Result<HttpResponse, Self::Error>> + Send + Sync + 'c>>;

    fn call(&'c self, request: HttpRequest) -> Self::Future {
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            let mut req_builder = self
                .client
                .request(parts.method, parts.uri.to_string())
                .body(body);
            for (name, value) in &parts.headers {
                req_builder = req_builder.header(name, value);
            }
            let mut response = req_builder.send().await.map_err(Box::new)?;
            let mut resp_builder = axum::http::Response::builder()
                .status(response.status())
                .version(response.version());
            for (name, value) in response.headers() {
                resp_builder = resp_builder.header(name, value);
            }
            if let Some(len) = response.content_length()
                && len > MAX_OIDC_HTTP_BODY_BYTES as u64
            {
                return Err(HttpClientError::Other(format!(
                    "OIDC HTTP response body exceeds {MAX_OIDC_HTTP_BODY_BYTES}-byte limit"
                )));
            }
            let initial_cap = response
                .content_length()
                .map_or(0, |l| (l as usize).min(MAX_OIDC_HTTP_BODY_BYTES));
            let mut bytes = Vec::with_capacity(initial_cap);
            while let Some(chunk) = response.chunk().await.map_err(Box::new)? {
                if bytes.len().saturating_add(chunk.len()) > MAX_OIDC_HTTP_BODY_BYTES {
                    return Err(HttpClientError::Other(format!(
                        "OIDC HTTP response body exceeds {MAX_OIDC_HTTP_BODY_BYTES}-byte limit"
                    )));
                }
                bytes.extend_from_slice(&chunk);
            }
            resp_builder.body(bytes).map_err(HttpClientError::Http)
        })
    }
}

#[derive(Debug)]
struct PendingOidcLogin {
    pkce_verifier: PkceCodeVerifier,
    nonce: Nonce,
    binding_hash: String,
    expires_at: Instant,
}

#[derive(Debug)]
struct CachedMetadata {
    metadata: CoreProviderMetadata,
    fetched_at: Instant,
}

/// Resolved OIDC identity returned after ID token verification and policy checks.
#[derive(Debug, Clone)]
pub struct OidcIdentity {
    pub identity: Identity,
    pub subject: String,
}

/// Generic OIDC + PKCE client manager configured from `[auth.oidc]`.
pub struct OidcAuth {
    issuer_url: IssuerUrl,
    client_id: ClientId,
    client_secret: Option<Zeroizing<String>>,
    redirect_url: RedirectUrl,
    provider_name: String,
    scopes: Vec<String>,
    allowed_emails: Vec<String>,
    allowed_domains: Vec<String>,
    auto_provision: bool,
    require_verified_email: bool,
    allow_insecure_lan_cookie: bool,
    http: Reqwest13HttpClient,
    metadata: RwLock<Option<CachedMetadata>>,
    discover_lock: tokio::sync::Mutex<()>,
    pending: Mutex<HashMap<String, PendingOidcLogin>>,
    login_rate_limiter: RateLimiter,
}

impl OidcAuth {
    /// Construct an [`OidcAuth`] manager from validated [`OidcConfig`].
    pub fn new(
        cfg: &OidcConfig,
        public_origin: Option<&str>,
        allow_insecure_lan_cookie: bool,
    ) -> anyhow::Result<Self> {
        let issuer_url = IssuerUrl::new(cfg.issuer_url.trim().to_owned())
            .map_err(|e| anyhow::anyhow!("invalid auth.oidc.issuer_url: {e}"))?;
        let redirect_str = cfg.effective_redirect_url(public_origin).ok_or_else(|| {
            anyhow::anyhow!(
                "auth.oidc.redirect_url (or top-level public_origin) is required for OIDC"
            )
        })?;
        let redirect_url = RedirectUrl::new(redirect_str)
            .map_err(|e| anyhow::anyhow!("invalid auth.oidc.redirect_url: {e}"))?;
        let client_secret = cfg.resolve_client_secret()?;
        let scopes = if cfg.scopes.is_empty() {
            vec!["email".into(), "profile".into()]
        } else {
            cfg.scopes.clone()
        };
        let provider_name = cfg
            .provider_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("SSO")
            .to_owned();
        let allowed_emails = cfg
            .allowed_emails
            .iter()
            .map(|e| e.trim().to_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        let allowed_domains = cfg
            .allowed_domains
            .iter()
            .map(|d| d.trim().trim_start_matches('@').to_lowercase())
            .filter(|d| !d.is_empty())
            .collect();

        Ok(Self {
            issuer_url,
            client_id: ClientId::new(cfg.client_id.trim().to_owned()),
            client_secret,
            redirect_url,
            provider_name,
            scopes,
            allowed_emails,
            allowed_domains,
            auto_provision: cfg.auto_provision,
            require_verified_email: cfg.require_verified_email,
            allow_insecure_lan_cookie,
            http: Reqwest13HttpClient::new()?,
            metadata: RwLock::new(None),
            discover_lock: tokio::sync::Mutex::new(()),
            pending: Mutex::new(HashMap::new()),
            login_rate_limiter: RateLimiter::new(
                OIDC_LOGIN_RATE_LIMIT_BURST,
                OIDC_LOGIN_RATE_LIMIT_WINDOW,
            ),
        })
    }

    /// Enforce per-client-IP rate limiting on `GET /api/auth/oidc/login`.
    pub fn check_login_rate_limit(&self, client_ip: &str) -> Result<(), u64> {
        self.login_rate_limiter.check(client_ip)
    }

    /// Human-readable OIDC provider display label (e.g. `"Authentik"`, `"Okta"`).
    #[must_use]
    pub fn provider_name(&self) -> &str {
        &self.provider_name
    }

    /// Whether unknown allowlisted users may be auto-provisioned on first OIDC sign-in.
    #[must_use]
    pub const fn auto_provision(&self) -> bool {
        self.auto_provision
    }

    fn oidc_cookie_name(&self) -> &'static str {
        if self.allow_insecure_lan_cookie {
            INSECURE_LAN_OIDC_COOKIE_NAME
        } else {
            SECURE_OIDC_COOKIE_NAME
        }
    }

    fn build_binding_cookie(&self, value: &str, max_age_secs: i64) -> LabResult<HeaderValue> {
        let mut builder = Cookie::build((self.oidc_cookie_name(), value))
            .http_only(true)
            .path("/")
            .same_site(SameSite::Lax)
            .max_age(cookie::time::Duration::seconds(max_age_secs.max(0)));
        if !self.allow_insecure_lan_cookie {
            builder = builder.secure(true);
        }
        HeaderValue::from_str(&builder.build().to_string())
            .map_err(|e| LabError::Other(format!("invalid oidc state cookie: {e}").into()))
    }

    /// Build a `Set-Cookie` header that clears the transient OIDC state-binding cookie.
    pub fn clear_binding_cookie(&self) -> LabResult<HeaderValue> {
        self.build_binding_cookie("", 0)
    }

    fn extract_binding_cookie(&self, headers: &HeaderMap) -> Option<String> {
        let target = self.oidc_cookie_name();
        for raw in headers.get_all(header::COOKIE) {
            let Ok(s) = raw.to_str() else { continue };
            for parsed in Cookie::split_parse(s).flatten() {
                if parsed.name() == target {
                    let v = parsed.value().trim();
                    if !v.is_empty() {
                        return Some(v.to_owned());
                    }
                }
            }
        }
        None
    }

    async fn discover_metadata(&self, force_refresh: bool) -> LabResult<CoreProviderMetadata> {
        if !force_refresh {
            let guard = crate::read_unpoison(&self.metadata);
            if let Some(cached) = guard.as_ref()
                && cached.fetched_at.elapsed() < DISCOVERY_CACHE_TTL
            {
                return Ok(cached.metadata.clone());
            }
        }

        let _lock = self.discover_lock.lock().await;
        if !force_refresh {
            let guard = crate::read_unpoison(&self.metadata);
            if let Some(cached) = guard.as_ref()
                && cached.fetched_at.elapsed() < DISCOVERY_CACHE_TTL
            {
                return Ok(cached.metadata.clone());
            }
        }

        let discovered = CoreProviderMetadata::discover_async(self.issuer_url.clone(), &self.http)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, issuer = %self.issuer_url.as_str(), "OIDC discovery failed");
                LabError::backend(
                    "Couldn't reach the OIDC identity provider",
                    Some("Check auth.oidc.issuer_url and outbound connectivity."),
                )
            })?;

        let mut guard = crate::write_unpoison(&self.metadata);
        *guard = Some(CachedMetadata {
            metadata: discovered.clone(),
            fetched_at: Instant::now(),
        });
        Ok(discovered)
    }

    /// Start an OIDC Authorization Code + PKCE S256 login flow.
    ///
    /// Returns `(authorize_redirect_url, set_cookie_header)`.
    pub async fn begin_login(&self) -> LabResult<(String, HeaderValue)> {
        let metadata = self.discover_metadata(false).await?;
        let client = CoreClient::from_provider_metadata(
            metadata,
            self.client_id.clone(),
            self.client_secret
                .as_ref()
                .map(|s| ClientSecret::new((**s).clone())),
        )
        .set_redirect_uri(self.redirect_url.clone());

        let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
        let mut req = client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .set_pkce_challenge(pkce_challenge);
        for scope in &self.scopes {
            if scope != "openid" {
                req = req.add_scope(Scope::new(scope.clone()));
            }
        }
        let (auth_url, csrf_state, nonce) = req.url();
        let (binding_raw, binding_hash) = db::generate_random_secret_and_hash();

        self.insert_pending_state(
            csrf_state.secret().clone(),
            PendingOidcLogin {
                pkce_verifier,
                nonce,
                binding_hash,
                expires_at: Instant::now() + OIDC_STATE_TTL,
            },
            Instant::now(),
        )?;

        let set_cookie =
            self.build_binding_cookie(&binding_raw, OIDC_STATE_TTL.as_secs() as i64)?;
        Ok((auth_url.to_string(), set_cookie))
    }

    /// Record an in-flight OIDC state, pruning expired entries first and rejecting new logins
    /// when full so unauthenticated floods cannot evict legitimate in-flight states.
    fn insert_pending_state(
        &self,
        state: String,
        entry: PendingOidcLogin,
        now: Instant,
    ) -> LabResult<()> {
        let mut map = crate::lock_unpoison(&self.pending);
        map.retain(|_, p| p.expires_at > now);
        if map.len() >= MAX_OIDC_STATES {
            return Err(LabError::backend(
                "Too many pending OIDC sign-in sessions; try again shortly",
                Some("Wait a moment and retry signing in with SSO."),
            ));
        }
        map.insert(state, entry);
        Ok(())
    }

    /// Complete the OIDC callback: validate `state` + browser cookie, exchange `code` + PKCE
    /// verifier, verify the ID token and nonce, enforce email/domain allowlists, and return the
    /// verified [`OidcIdentity`].
    pub async fn complete_callback(
        &self,
        headers: &HeaderMap,
        code: &str,
        state: &str,
    ) -> LabResult<OidcIdentity> {
        let binding_cookie = self.extract_binding_cookie(headers).ok_or_else(|| {
            LabError::unauthenticated("Missing OIDC login state cookie; start sign-in again.")
        })?;
        let pending = {
            let mut map = crate::lock_unpoison(&self.pending);
            let now = Instant::now();
            map.retain(|_, p| p.expires_at > now);
            map.remove(state)
        }
        .ok_or_else(|| {
            LabError::unauthenticated("Invalid or expired OIDC login state; start sign-in again.")
        })?;

        let presented_hash = db::hash_token(&binding_cookie);
        if !bool::from(
            presented_hash
                .as_bytes()
                .ct_eq(pending.binding_hash.as_bytes()),
        ) {
            return Err(LabError::unauthenticated(
                "OIDC login session mismatch; start sign-in again.",
            ));
        }

        let metadata = self.discover_metadata(false).await?;
        let client = CoreClient::from_provider_metadata(
            metadata,
            self.client_id.clone(),
            self.client_secret
                .as_ref()
                .map(|s| ClientSecret::new((**s).clone())),
        )
        .set_redirect_uri(self.redirect_url.clone());

        let token_request = client
            .exchange_code(AuthorizationCode::new(code.to_owned()))
            .map_err(|e| {
                tracing::warn!(error = %e, "OIDC provider missing token endpoint");
                LabError::backend("OIDC provider has no token endpoint configured", None)
            })?
            .set_pkce_verifier(pending.pkce_verifier);

        let token_response = token_request.request_async(&self.http).await.map_err(|e| {
            tracing::warn!(error = %e, "OIDC token exchange failed");
            LabError::unauthenticated("OIDC token exchange failed; try signing in again.")
        })?;

        let id_token = token_response
            .id_token()
            .ok_or_else(|| LabError::unauthenticated("OIDC provider did not return an ID token"))?;
        let first_attempt = {
            let verifier = client.id_token_verifier();
            id_token.claims(&verifier, &pending.nonce).cloned()
        };
        let (claims, refreshed_client) = match first_attempt {
            Ok(claims) => (claims, None),
            Err(ClaimsVerificationError::SignatureVerification(sig_err)) => {
                // The IdP may have rotated its signing JWKS since discovery was cached (24h TTL).
                // Refresh discovery + JWKS once and retry verification.
                tracing::info!(
                    error = %sig_err,
                    "OIDC ID token signature verification failed; refreshing provider JWKS"
                );
                let refreshed = self.discover_metadata(true).await?;
                let next_client = CoreClient::from_provider_metadata(
                    refreshed,
                    self.client_id.clone(),
                    self.client_secret
                        .as_ref()
                        .map(|s| ClientSecret::new((**s).clone())),
                )
                .set_redirect_uri(self.redirect_url.clone());
                let claims = {
                    let verifier = next_client.id_token_verifier();
                    id_token
                        .claims(&verifier, &pending.nonce)
                        .cloned()
                        .map_err(|e| {
                            tracing::warn!(
                                error = %e,
                                "OIDC ID token verification failed after JWKS refresh"
                            );
                            LabError::unauthenticated("OIDC ID token verification failed")
                        })?
                };
                (claims, Some(next_client))
            }
            Err(e) => {
                tracing::warn!(error = %e, "OIDC ID token verification failed");
                return Err(LabError::unauthenticated(
                    "OIDC ID token verification failed",
                ));
            }
        };
        let active_client = refreshed_client.as_ref().unwrap_or(&client);
        let verifier = active_client.id_token_verifier();

        if let Some(expected_at_hash) = claims.access_token_hash() {
            let alg = id_token.signing_alg().map_err(|e| {
                tracing::warn!(error = %e, "OIDC ID token signing alg unavailable");
                LabError::unauthenticated("OIDC ID token verification failed")
            })?;
            let key = id_token.signing_key(&verifier).map_err(|e| {
                tracing::warn!(error = %e, "OIDC ID token signing key unavailable");
                LabError::unauthenticated("OIDC ID token verification failed")
            })?;
            let actual_at_hash =
                AccessTokenHash::from_token(token_response.access_token(), alg, key).map_err(
                    |e| {
                        tracing::warn!(error = %e, "OIDC at_hash computation failed");
                        LabError::unauthenticated("OIDC access token hash mismatch")
                    },
                )?;
            if actual_at_hash != *expected_at_hash {
                return Err(LabError::unauthenticated("OIDC access token hash mismatch"));
            }
        }

        if self.require_verified_email && claims.email_verified() != Some(true) {
            return Err(LabError::forbidden(
                "Your OIDC account email is not verified",
                Some("Verify your email address with your identity provider and try again."),
            ));
        }

        let email = claims
            .email()
            .map(|e| e.as_str().trim().to_lowercase())
            .filter(|e| !e.is_empty() && e.contains('@'))
            .ok_or_else(|| {
                LabError::forbidden(
                    "Your OIDC identity did not include an email claim",
                    Some("Ensure the identity provider grants the 'email' scope and claim."),
                )
            })?;

        if !self.is_email_allowed(&email) {
            tracing::warn!(email = %email, "OIDC sign-in blocked by email/domain allowlist");
            return Err(LabError::forbidden(
                "Your account is not authorized to use this Testlab instance",
                Some("Ask the Testlab administrator to allow your email or domain."),
            ));
        }

        let display_name = claims
            .name()
            .and_then(|n| n.get(None))
            .map(|s| s.as_str().trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                claims
                    .preferred_username()
                    .map(|u| u.as_str().trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| email.split('@').next().unwrap_or(&email).to_owned());

        Ok(OidcIdentity {
            identity: Identity {
                login: email,
                display_name,
            },
            subject: claims.subject().as_str().to_owned(),
        })
    }

    fn is_email_allowed(&self, email: &str) -> bool {
        if self.allowed_emails.is_empty() && self.allowed_domains.is_empty() {
            return true;
        }
        if self.allowed_emails.iter().any(|allowed| allowed == email) {
            return true;
        }
        if let Some((_, domain)) = email.rsplit_once('@')
            && self.allowed_domains.iter().any(|d| d == domain)
        {
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    fn test_oidc_auth() -> OidcAuth {
        let cfg = OidcConfig {
            issuer_url: "https://idp.example.com".into(),
            client_id: "testlab".into(),
            client_secret: Some("secret".into()),
            redirect_url: Some("https://lab.example.com/api/auth/oidc/callback".into()),
            ..OidcConfig::default()
        };
        OidcAuth::new(&cfg, Some("https://lab.example.com"), false).unwrap()
    }

    fn dummy_pending(expires_at: Instant) -> PendingOidcLogin {
        let (_, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
        PendingOidcLogin {
            pkce_verifier,
            nonce: Nonce::new_random(),
            binding_hash: "hash".into(),
            expires_at,
        }
    }

    #[test]
    fn insert_pending_state_prunes_expired_first_and_never_evicts_fresh_entries() {
        let auth = test_oidc_auth();
        let now = Instant::now();
        let fresh_expiry = now + OIDC_STATE_TTL;

        // Fill table to capacity with fresh entries.
        for i in 0..MAX_OIDC_STATES {
            auth.insert_pending_state(format!("fresh-{i}"), dummy_pending(fresh_expiry), now)
                .unwrap();
        }

        // Next insert must be rejected rather than evicting any fresh entry.
        let err = auth
            .insert_pending_state("overflow".into(), dummy_pending(fresh_expiry), now)
            .unwrap_err();
        assert!(matches!(err, LabError::Backend { .. }), "{err:?}");
        {
            let map = crate::lock_unpoison(&auth.pending);
            assert_eq!(map.len(), MAX_OIDC_STATES);
            assert!(map.contains_key("fresh-0"));
            assert!(!map.contains_key("overflow"));
        }

        // Replace one entry with an already-expired timestamp; inserting must prune it first
        // and admit the new entry while keeping all other fresh entries intact.
        {
            let mut map = crate::lock_unpoison(&auth.pending);
            map.insert("fresh-0".into(), dummy_pending(now));
        }
        auth.insert_pending_state("after-prune".into(), dummy_pending(fresh_expiry), now)
            .unwrap();
        let map = crate::lock_unpoison(&auth.pending);
        assert_eq!(map.len(), MAX_OIDC_STATES);
        assert!(!map.contains_key("fresh-0"));
        assert!(map.contains_key("fresh-1"));
        assert!(map.contains_key("after-prune"));
    }

    #[test]
    fn login_rate_limiter_throttles_burst_per_ip() {
        let auth = test_oidc_auth();
        for _ in 0..OIDC_LOGIN_RATE_LIMIT_BURST {
            assert!(auth.check_login_rate_limit("203.0.113.10").is_ok());
        }
        assert!(auth.check_login_rate_limit("203.0.113.10").is_err());
        // Different client IP stays unaffected.
        assert!(auth.check_login_rate_limit("203.0.113.11").is_ok());
    }

    #[tokio::test]
    async fn oidc_http_client_caps_oversized_response_bodies() {
        use axum::Router;
        use axum::body::Body;
        use axum::routing::get;
        use futures_util::stream;

        let app = Router::new()
            .route("/ok", get(|| async { "small-oidc-body" }))
            .route(
                "/too-big-cl",
                get(|| async { vec![b'a'; MAX_OIDC_HTTP_BODY_BYTES + 1] }),
            )
            .route(
                "/too-big-chunked",
                get(|| async {
                    let chunk_size = 64 * 1024;
                    let chunks = (MAX_OIDC_HTTP_BODY_BYTES / chunk_size) + 2;
                    let s = stream::iter(
                        (0..chunks).map(move |_| Ok::<_, std::io::Error>(vec![b'b'; chunk_size])),
                    );
                    Body::from_stream(s)
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = AbortOnDrop(tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        }));

        let client = Reqwest13HttpClient::new().unwrap();

        let ok_req = axum::http::Request::builder()
            .uri(format!("http://{addr}/ok"))
            .body(Vec::new())
            .unwrap();
        let ok_resp = client.call(ok_req).await.unwrap();
        assert_eq!(ok_resp.body(), b"small-oidc-body");

        for path in ["/too-big-cl", "/too-big-chunked"] {
            let req = axum::http::Request::builder()
                .uri(format!("http://{addr}{path}"))
                .body(Vec::new())
                .unwrap();
            let err = client.call(req).await.unwrap_err();
            assert!(
                matches!(err, HttpClientError::Other(ref msg) if msg.contains("exceeds")),
                "expected size-cap error for {path}, got {err:?}"
            );
        }
    }
}
