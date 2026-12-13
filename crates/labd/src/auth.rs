//! Multi-method authentication and authorization:
//!
//! - **Human browser sessions**: DB-backed session cookies from invite-only local accounts
//!   (Argon2id + optional TOTP 2FA) or OIDC + PKCE, plus optional Cloudflare Access RS256 JWTs
//!   from `Cf-Access-Jwt-Assertion` verified against cached JWKS
//!   (`https://<team>/cdn-cgi/access/certs`) with a mandatory `allowed_emails` allowlist
//!   (never trusts `Cf-Access-Authenticated-User-Email`).
//! - **Remote MCP & CLI (`labctl`)**: scoped Bearer API tokens (`Authorization: Bearer lab_...`)
//!   backed by SHA-256 hashes in PostgreSQL (`api_tokens`), with constant-time verification,
//!   per-request revocation/expiry checks, granular scopes (`lab:read`, `lab:vm`, `lab:packs`,
//!   `lab:guest`), server-enforced `machine_prefix`, and hard-blocked admin/sensitive routes.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::{HeaderMap, Method, header, request::Parts};
use axum::middleware::Next;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lab_core::{Image, LabError, LabResult, Machine, Role, TokenScope, User};
use serde::Deserialize;
use serde_json::Value;
use subtle::ConstantTimeEq as _;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth_local::LocalSessionAuth;
use crate::config::CloudflareAccessConfig;
use crate::db::{self, Db};
use crate::error::AppError;
use crate::error::rate_limited_response;
use crate::ratelimit::resolve_client_ip;
use crate::state::AppState;

/// Header populated by Cloudflare Access containing the signed RS256 identity JWT.
pub const CF_ACCESS_JWT_HEADER: &str = "cf-access-jwt-assertion";

/// JWKS cache TTL (24 hours).
const JWKS_CACHE_TTL: Duration = Duration::from_hours(24);
/// Minimum interval between outbound JWKS refreshes triggered by an unknown `kid`.
const JWKS_REFRESH_COOLDOWN: Duration = Duration::from_secs(60);
/// Clock skew leeway for JWT `exp` / `iat` / `nbf` validation.
const JWT_LEEWAY_SECS: i64 = 60;

/// Who is making a request, as reported by the identity source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub login: String,
    pub display_name: String,
}

/// Verified claims of a Bearer API token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenClaims {
    pub id: Uuid,
    pub name: String,
    pub token_prefix: String,
    pub scopes: Vec<TokenScope>,
    pub machine_prefix: Option<String>,
    pub allowed_secret_refs: Option<Vec<String>>,
}

/// How the caller authenticated on this request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthMethod {
    /// Human browser session backed by PostgreSQL `user_sessions` (local password/TOTP or OIDC).
    LocalSession { session_id: Uuid },
    /// Human browser session verified via Cloudflare Access RS256 JWT.
    CloudflareAccess,
    /// Scoped Bearer API token (`Authorization: Bearer lab_...`).
    ApiToken(TokenClaims),
    /// Dev / test identity (`dev_user` or test harness).
    Dev,
}

impl AuthMethod {
    /// Short audit label for `audit_log.detail_json`.
    pub const fn audit_label(&self) -> &'static str {
        match self {
            Self::LocalSession { .. } => "local_session",
            Self::CloudflareAccess => "cf_access",
            Self::ApiToken(_) => "api_token",
            Self::Dev => "dev",
        }
    }
}

/// Authenticated identity paired with the mechanism that proved it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAuth {
    pub identity: Identity,
    pub method: AuthMethod,
}

/// Turns a request (peer address + headers) into an authenticated identity, or `None` = unauthenticated.
#[async_trait]
pub trait IdentityResolver: Send + Sync {
    async fn identify(
        &self,
        peer: Option<SocketAddr>,
        headers: &HeaderMap,
    ) -> LabResult<Option<ResolvedAuth>>;

    /// Fast-path identity resolution that also returns the already-loaded active [`User`] when
    /// the backing authenticator already fetched and verified `UserAuthRecord` from PostgreSQL,
    /// avoiding redundant `upsert_user` + `is_user_disabled` queries in [`require_user`].
    async fn identify_with_user(
        &self,
        peer: Option<SocketAddr>,
        headers: &HeaderMap,
    ) -> LabResult<Option<(ResolvedAuth, Option<User>)>> {
        Ok(self.identify(peer, headers).await?.map(|r| (r, None)))
    }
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
    async fn identify(
        &self,
        _: Option<SocketAddr>,
        _: &HeaderMap,
    ) -> LabResult<Option<ResolvedAuth>> {
        Ok(Some(ResolvedAuth {
            identity: self.0.clone(),
            method: AuthMethod::Dev,
        }))
    }
}

/// Decoded RSA public key components from a JWK (`kty: "RSA"`).
#[derive(Debug, Clone)]
pub struct RsaPublicKeyJwk {
    pub n: Vec<u8>,
    pub e: Vec<u8>,
}

#[derive(Debug, Default)]
struct JwksCache {
    keys: HashMap<String, RsaPublicKeyJwk>,
    fetched_at: Option<Instant>,
    last_refresh_attempt: Option<Instant>,
    static_only: bool,
}

/// Verifies Cloudflare Access RS256 JWTs from `Cf-Access-Jwt-Assertion` against cached JWKS.
pub struct CloudflareAccessAuth {
    team_domain: String,
    expected_iss: String,
    aud: Vec<String>,
    allowed_emails: Vec<String>,
    jwks_url: String,
    client: reqwest::Client,
    jwks: RwLock<JwksCache>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl CloudflareAccessAuth {
    /// Construct a production Cloudflare Access JWT verifier fetching JWKS from
    /// `https://<team_domain>/cdn-cgi/access/certs`.
    pub fn new(cfg: CloudflareAccessConfig) -> anyhow::Result<Self> {
        let team_domain = cfg.team_domain.trim().to_ascii_lowercase();
        let expected_iss = format!("https://{team_domain}");
        let jwks_url = format!("{expected_iss}/cdn-cgi/access/certs");
        let allowed_emails = cfg
            .allowed_emails
            .into_iter()
            .map(|e| e.trim().to_lowercase())
            .collect();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .user_agent(concat!("labd/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            team_domain,
            expected_iss,
            aud: cfg.aud,
            allowed_emails,
            jwks_url,
            client,
            jwks: RwLock::new(JwksCache::default()),
            refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Construct a verifier pre-loaded with static RSA keys (no outbound JWKS network fetches;
    /// intended for deterministic unit and security tests).
    pub fn with_static_keys(
        cfg: CloudflareAccessConfig,
        keys: HashMap<String, RsaPublicKeyJwk>,
    ) -> Self {
        let team_domain = cfg.team_domain.trim().to_ascii_lowercase();
        let expected_iss = format!("https://{team_domain}");
        let jwks_url = format!("{expected_iss}/cdn-cgi/access/certs");
        let allowed_emails = cfg
            .allowed_emails
            .into_iter()
            .map(|e| e.trim().to_lowercase())
            .collect();
        Self {
            team_domain,
            expected_iss,
            aud: cfg.aud,
            allowed_emails,
            jwks_url,
            client: reqwest::Client::new(),
            jwks: RwLock::new(JwksCache {
                keys,
                fetched_at: Some(Instant::now()),
                last_refresh_attempt: Some(Instant::now()),
                static_only: true,
            }),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    #[cfg(test)]
    fn with_jwks_url(cfg: CloudflareAccessConfig, jwks_url: String) -> Self {
        let team_domain = cfg.team_domain.trim().to_ascii_lowercase();
        let expected_iss = format!("https://{team_domain}");
        let allowed_emails = cfg
            .allowed_emails
            .into_iter()
            .map(|e| e.trim().to_lowercase())
            .collect();
        Self {
            team_domain,
            expected_iss,
            aud: cfg.aud,
            allowed_emails,
            jwks_url,
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .connect_timeout(Duration::from_secs(5))
                .build()
                .expect("test reqwest client"),
            jwks: RwLock::new(JwksCache::default()),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    async fn get_key(&self, kid: &str) -> LabResult<Option<RsaPublicKeyJwk>> {
        // Fast path: warm cache hit without contending on the refresh mutex.
        {
            let cache = crate::read_unpoison(&self.jwks);
            let stale = cache
                .fetched_at
                .is_none_or(|t| t.elapsed() >= JWKS_CACHE_TTL);
            if !stale && let Some(k) = cache.keys.get(kid) {
                return Ok(Some(k.clone()));
            }
            if cache.static_only {
                return Ok(cache.keys.get(kid).cloned());
            }
        }

        // Slow path: serialize outbound JWKS refresh so concurrent cold-start / key-rotation
        // requests wait for the in-flight fetch instead of observing an empty cache.
        let _refresh_guard = self.refresh_lock.lock().await;

        let needs_refresh = {
            let cache = crate::read_unpoison(&self.jwks);
            let stale = cache
                .fetched_at
                .is_none_or(|t| t.elapsed() >= JWKS_CACHE_TTL);
            if !stale && let Some(k) = cache.keys.get(kid) {
                return Ok(Some(k.clone()));
            }
            if cache.static_only {
                return Ok(cache.keys.get(kid).cloned());
            }
            cache
                .last_refresh_attempt
                .is_none_or(|t| t.elapsed() >= JWKS_REFRESH_COOLDOWN)
        };

        if needs_refresh {
            self.refresh_jwks().await?;
        }

        let cache = crate::read_unpoison(&self.jwks);
        Ok(cache.keys.get(kid).cloned())
    }

    async fn refresh_jwks(&self) -> LabResult<()> {
        /// Hard upper bound for a Cloudflare Access JWKS response body (512 KiB).
        const MAX_JWKS_RESPONSE_BYTES: usize = 512 * 1024;

        // Caller holds `self.refresh_lock`.
        {
            let mut cache = crate::write_unpoison(&self.jwks);
            if cache.static_only {
                return Ok(());
            }
            if let Some(last) = cache.last_refresh_attempt
                && last.elapsed() < JWKS_REFRESH_COOLDOWN
            {
                return Ok(());
            }
            // Record the attempt timestamp before the outbound request so network errors,
            // non-200 responses, and invalid payloads still obey the refresh cooldown.
            cache.last_refresh_attempt = Some(Instant::now());
        }

        let mut resp = self.client.get(&self.jwks_url).send().await.map_err(|e| {
            tracing::warn!(error = %e, team = %self.team_domain, "Cloudflare Access JWKS fetch failed");
            LabError::backend(
                "Couldn't fetch Cloudflare Access signing keys",
                Some("Check outbound HTTPS connectivity to your Cloudflare Access team domain."),
            )
        })?;
        if !resp.status().is_success() {
            let status = resp.status();
            tracing::warn!(%status, team = %self.team_domain, "Cloudflare Access JWKS non-200");
            return Err(LabError::backend(
                "Couldn't fetch Cloudflare Access signing keys",
                Some("Verify auth.cloudflare_access.team_domain in labd.toml."),
            ));
        }
        if resp
            .content_length()
            .is_some_and(|len| len > MAX_JWKS_RESPONSE_BYTES as u64)
        {
            tracing::warn!(
                team = %self.team_domain,
                content_length = ?resp.content_length(),
                "Cloudflare Access JWKS response exceeded size cap"
            );
            return Err(LabError::backend(
                "Cloudflare Access signing keys response was too large",
                None,
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| {
            tracing::warn!(error = %e, team = %self.team_domain, "Cloudflare Access JWKS body read failed");
            LabError::backend(
                "Couldn't read Cloudflare Access signing keys",
                Some("Check outbound HTTPS connectivity to your Cloudflare Access team domain."),
            )
        })? {
            if body.len().saturating_add(chunk.len()) > MAX_JWKS_RESPONSE_BYTES {
                tracing::warn!(
                    team = %self.team_domain,
                    "Cloudflare Access JWKS stream exceeded size cap"
                );
                return Err(LabError::backend(
                    "Cloudflare Access signing keys response was too large",
                    None,
                ));
            }
            body.extend_from_slice(&chunk);
        }
        let doc: JwksDoc = serde_json::from_slice(&body).map_err(|e| {
            tracing::warn!(error = %e, "Cloudflare Access JWKS decode failed");
            LabError::backend("Cloudflare Access signing keys were invalid JSON", None)
        })?;

        let mut parsed = HashMap::new();
        for jwk in doc.keys {
            if jwk.kty != "RSA" {
                continue;
            }
            let (Some(kid), Some(n_b64), Some(e_b64)) = (jwk.kid, jwk.n, jwk.e) else {
                continue;
            };
            if let (Ok(n), Ok(e)) = (
                URL_SAFE_NO_PAD.decode(&n_b64),
                URL_SAFE_NO_PAD.decode(&e_b64),
            ) {
                parsed.insert(kid, RsaPublicKeyJwk { n, e });
            }
        }
        let now = Instant::now();
        let mut cache = crate::write_unpoison(&self.jwks);
        cache.last_refresh_attempt = Some(now);
        if !parsed.is_empty() {
            cache.keys = parsed;
            cache.fetched_at = Some(now);
        }
        Ok(())
    }

    /// Validate a raw Cloudflare Access JWT string.
    ///
    /// Returns:
    /// - `Ok(Some(ResolvedAuth))` on valid allowlisted human JWT
    /// - `Ok(None)` on missing/malformed/invalid-signature/expired/service-token JWT (`401`)
    /// - `Err(LabError::Forbidden)` when the JWT is cryptographically valid for an email not in
    ///   `allowed_emails` (`403`)
    pub async fn verify_jwt(&self, token: &str) -> LabResult<Option<ResolvedAuth>> {
        let mut parts = token.trim().split('.');
        let (Some(h_b64), Some(p_b64), Some(s_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            tracing::debug!(reason = "malformed_jwt", "Cloudflare Access JWT rejected");
            return Ok(None);
        };

        let Ok(h_bytes) = URL_SAFE_NO_PAD.decode(h_b64) else {
            tracing::debug!(
                reason = "invalid_header_b64",
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        };
        let Ok(header) = serde_json::from_slice::<JwtHeader>(&h_bytes) else {
            tracing::debug!(
                reason = "invalid_header_json",
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        };
        // Reject alg=none, HS256, etc.: only RS256 is accepted.
        if header.alg != "RS256" {
            tracing::warn!(
                reason = "unsupported_alg",
                alg = %header.alg,
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        }
        let Some(kid) = header.kid.as_deref().filter(|k| !k.is_empty()) else {
            tracing::debug!(reason = "missing_kid", "Cloudflare Access JWT rejected");
            return Ok(None);
        };

        let Some(key) = self.get_key(kid).await? else {
            tracing::warn!(
                reason = "kid_not_found",
                kid,
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        };

        let Ok(sig) = URL_SAFE_NO_PAD.decode(s_b64) else {
            tracing::debug!(reason = "invalid_sig_b64", "Cloudflare Access JWT rejected");
            return Ok(None);
        };
        let signing_input = format!("{h_b64}.{p_b64}");
        let verifier = RsaPublicKeyComponents {
            n: key.n.as_slice(),
            e: key.e.as_slice(),
        };
        if verifier
            .verify(&RSA_PKCS1_2048_8192_SHA256, signing_input.as_bytes(), &sig)
            .is_err()
        {
            tracing::warn!(
                reason = "bad_signature",
                kid,
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        }

        let Ok(p_bytes) = URL_SAFE_NO_PAD.decode(p_b64) else {
            tracing::debug!(
                reason = "invalid_payload_b64",
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        };
        let Ok(claims) = serde_json::from_slice::<CfAccessClaims>(&p_bytes) else {
            tracing::debug!(
                reason = "invalid_payload_json",
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        };

        // Validate issuer.
        if claims.iss.as_deref() != Some(self.expected_iss.as_str()) {
            tracing::warn!(
                reason = "iss_mismatch",
                expected = %self.expected_iss,
                got = ?claims.iss,
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        }
        // Validate audience (string or array).
        let aud_ok = match &claims.aud {
            Some(AudClaim::One(a)) => self.aud.iter().any(|expected| expected == a),
            Some(AudClaim::Many(list)) => list
                .iter()
                .any(|a| self.aud.iter().any(|expected| expected == a)),
            None => false,
        };
        if !aud_ok {
            tracing::warn!(reason = "aud_mismatch", "Cloudflare Access JWT rejected");
            return Ok(None);
        }

        // Validate exp / iat / nbf with 60s leeway.
        let now_ts = OffsetDateTime::now_utc().unix_timestamp();
        let Some(exp) = claims.exp else {
            tracing::warn!(reason = "missing_exp", "Cloudflare Access JWT rejected");
            return Ok(None);
        };
        if now_ts > exp + JWT_LEEWAY_SECS {
            tracing::warn!(
                reason = "expired",
                exp,
                now = now_ts,
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        }
        let Some(iat) = claims.iat else {
            tracing::warn!(reason = "missing_iat", "Cloudflare Access JWT rejected");
            return Ok(None);
        };
        if iat > now_ts + JWT_LEEWAY_SECS {
            tracing::warn!(
                reason = "iat_future",
                iat,
                now = now_ts,
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        }
        if let Some(nbf) = claims.nbf
            && nbf > now_ts + JWT_LEEWAY_SECS
        {
            tracing::warn!(
                reason = "nbf_future",
                nbf,
                now = now_ts,
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        }

        // Require human app JWT: reject Service Token JWTs (which lack `sub` and `email`).
        if claims.token_type.as_deref() != Some("app") {
            tracing::warn!(
                reason = "non_app_token",
                token_type = ?claims.token_type,
                "Cloudflare Access JWT rejected"
            );
            return Ok(None);
        }
        if claims.sub.as_deref().is_none_or(|s| s.trim().is_empty()) {
            tracing::warn!(reason = "missing_sub", "Cloudflare Access JWT rejected");
            return Ok(None);
        }
        let Some(email) = claims
            .email
            .as_deref()
            .map(|e| e.trim().to_lowercase())
            .filter(|e| !e.is_empty() && e.contains('@'))
        else {
            tracing::warn!(reason = "missing_email", "Cloudflare Access JWT rejected");
            return Ok(None);
        };

        // Mandatory allowlist: no open signup.
        if !self.allowed_emails.iter().any(|allowed| allowed == &email) {
            tracing::warn!(
                reason = "email_not_allowed",
                email = %email,
                "Cloudflare Access JWT forbidden"
            );
            return Err(LabError::forbidden(
                "Your account is not authorized to use this Testlab instance",
                Some("Ask the Testlab administrator to add your email to allowed_emails."),
            ));
        }

        let display_name = email.split('@').next().unwrap_or(&email).to_owned();
        Ok(Some(ResolvedAuth {
            identity: Identity {
                login: email,
                display_name,
            },
            method: AuthMethod::CloudflareAccess,
        }))
    }
}

#[derive(Deserialize)]
struct JwksDoc {
    #[serde(default)]
    keys: Vec<JwkKey>,
}

#[derive(Deserialize)]
struct JwkKey {
    #[serde(default)]
    kty: String,
    kid: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Deserialize)]
struct JwtHeader {
    #[serde(default)]
    alg: String,
    kid: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AudClaim {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct CfAccessClaims {
    iss: Option<String>,
    aud: Option<AudClaim>,
    exp: Option<i64>,
    iat: Option<i64>,
    nbf: Option<i64>,
    #[serde(rename = "type")]
    token_type: Option<String>,
    sub: Option<String>,
    email: Option<String>,
}

/// Authenticates `Authorization: Bearer lab_...` API tokens against PostgreSQL `api_tokens`.
pub struct ApiTokenAuth {
    db: Db,
}

impl ApiTokenAuth {
    pub const fn new(db: Db) -> Self {
        Self { db }
    }

    /// Verify a raw Bearer token secret against `api_tokens`.
    pub async fn verify_bearer(&self, raw_token: &str) -> LabResult<Option<ResolvedAuth>> {
        Ok(self
            .verify_bearer_with_user(raw_token)
            .await?
            .map(|(resolved, _)| resolved))
    }

    /// Verify a raw Bearer token secret against `api_tokens`, returning both [`ResolvedAuth`] and
    /// the active [`User`] already loaded from PostgreSQL.
    pub async fn verify_bearer_with_user(
        &self,
        raw_token: &str,
    ) -> LabResult<Option<(ResolvedAuth, User)>> {
        let secret = raw_token.trim();
        if secret.is_empty() || !secret.starts_with("lab_") {
            return Ok(None);
        }
        let hash = db::hash_token(secret);
        let Some((token, stored_hash)) = db::find_token_by_hash(&self.db, &hash).await? else {
            return Ok(None);
        };
        // Constant-time digest comparison.
        if !bool::from(hash.as_bytes().ct_eq(stored_hash.as_bytes())) {
            return Ok(None);
        }
        if token.revoked_at.is_some() {
            return Ok(None);
        }
        if let Some(exp) = token.expires_at
            && OffsetDateTime::now_utc() >= exp
        {
            return Ok(None);
        }
        let Some(record) = db::get_user_auth_record(&self.db, token.user_id).await? else {
            return Ok(None);
        };
        if record.disabled_at.is_some() {
            return Ok(None);
        }
        let owner = record.user;
        if let Err(e) = db::touch_token_last_used(&self.db, token.id).await {
            tracing::warn!(error = %e, token_id = %token.id, "failed to update token last_used_at");
        }
        let resolved = ResolvedAuth {
            identity: Identity {
                login: owner.login.clone(),
                display_name: owner.display_name.clone(),
            },
            method: AuthMethod::ApiToken(TokenClaims {
                id: token.id,
                name: token.name,
                token_prefix: token.token_prefix,
                scopes: token.scopes,
                machine_prefix: token.machine_prefix,
                allowed_secret_refs: token.allowed_secret_refs,
            }),
        };
        Ok(Some((resolved, owner)))
    }
}

/// Extract a Bearer token from `Authorization` if the header uses the `Bearer` scheme.
pub fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let val = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    if val.len() >= 7 && val[..7].eq_ignore_ascii_case("bearer ") {
        Some(val[7..].trim())
    } else {
        None
    }
}

/// Production composite resolver:
/// 1. If `Authorization: Bearer ...` is present, authenticates strictly via [`ApiTokenAuth`]
///    (never falls back to Cloudflare Access or session cookies on a bad/revoked Bearer token).
/// 2. Otherwise, if `Cf-Access-Jwt-Assertion` is present and [`CloudflareAccessAuth`] is
///    configured, authenticates via Cloudflare Access JWT verification.
/// 3. Otherwise, if DB-backed human sessions (local or OIDC) are enabled, authenticates via
///    [`LocalSessionAuth`] session cookie.
pub struct CompositeAuth {
    tokens: ApiTokenAuth,
    cf_access: Option<CloudflareAccessAuth>,
    local: Option<LocalSessionAuth>,
}

impl CompositeAuth {
    /// Construct a production resolver with DB-backed local sessions enabled (secure cookies)
    /// alongside API tokens and optional Cloudflare Access.
    pub fn new(db: Db, cf_access: Option<CloudflareAccessAuth>) -> Self {
        Self::with_options(db, cf_access, true, false)
    }

    /// Construct a resolver with explicit local/OIDC session cookie settings.
    pub fn with_options(
        db: Db,
        cf_access: Option<CloudflareAccessAuth>,
        session_cookies_enabled: bool,
        allow_insecure_lan_cookie: bool,
    ) -> Self {
        let local = session_cookies_enabled
            .then(|| LocalSessionAuth::new(db.clone(), allow_insecure_lan_cookie));
        Self {
            tokens: ApiTokenAuth::new(db),
            cf_access,
            local,
        }
    }
}

#[async_trait]
impl IdentityResolver for CompositeAuth {
    async fn identify(
        &self,
        peer: Option<SocketAddr>,
        headers: &HeaderMap,
    ) -> LabResult<Option<ResolvedAuth>> {
        Ok(self
            .identify_with_user(peer, headers)
            .await?
            .map(|(resolved, _)| resolved))
    }

    async fn identify_with_user(
        &self,
        _: Option<SocketAddr>,
        headers: &HeaderMap,
    ) -> LabResult<Option<(ResolvedAuth, Option<User>)>> {
        if let Some(bearer) = extract_bearer(headers) {
            return Ok(self
                .tokens
                .verify_bearer_with_user(bearer)
                .await?
                .map(|(resolved, user)| (resolved, Some(user))));
        }
        if let Some(cf) = &self.cf_access
            && let Some(jwt) = headers
                .get(CF_ACCESS_JWT_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            return Ok(cf.verify_jwt(jwt).await?.map(|r| (r, None)));
        }
        if let Some(local) = &self.local {
            return Ok(local.verify_headers(headers).await?.map(|r| (r, None)));
        }
        Ok(None)
    }
}

/// The authenticated user and auth context, put in request extensions by [`require_user`].
#[derive(Debug, Clone)]
pub struct CurrentUser(pub User, pub AuthMethod, pub Option<String>);

impl CurrentUser {
    /// Construct a [`CurrentUser`] with no MCP client tag.
    pub fn new(user: User, method: AuthMethod) -> Self {
        Self(user, method, None)
    }

    /// Attach an MCP client name (from `initialize.clientInfo.name` or HTTP header) for audit logs.
    #[must_use]
    pub fn with_mcp_client(mut self, name: Option<String>) -> Self {
        self.2 = name;
        self
    }

    pub fn is_admin(&self) -> bool {
        self.0.role.is_admin()
    }

    pub fn is_operator_or_admin(&self) -> bool {
        self.0.role.is_operator_or_admin()
    }

    pub fn is_viewer(&self) -> bool {
        self.0.role.is_viewer()
    }

    pub fn can_manage_infra(&self) -> bool {
        self.0.role.can_manage_infra()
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

    pub fn require_operator_or_admin(&self) -> LabResult<()> {
        if self.is_operator_or_admin() {
            Ok(())
        } else {
            Err(LabError::forbidden(
                "Only operators or admins can do that",
                Some("Ask an operator or admin for access."),
            ))
        }
    }

    pub fn require_not_viewer(&self) -> LabResult<()> {
        if self.is_viewer() {
            Err(LabError::forbidden(
                "Viewer accounts are read-only",
                Some("Ask an admin to upgrade your role to Member or higher."),
            ))
        } else {
            Ok(())
        }
    }

    /// Group UUIDs this user belongs to.
    pub fn group_ids(&self) -> Vec<Uuid> {
        self.0.groups.iter().map(|g| g.group_id).collect()
    }

    /// Whether this user belongs to `group_id`.
    pub fn in_group(&self, group_id: Uuid) -> bool {
        self.0.groups.iter().any(|g| g.group_id == group_id)
    }

    /// Whether this user is a [`lab_core::GroupRole::Manager`] of `group_id`.
    pub fn is_group_manager(&self, group_id: Uuid) -> bool {
        self.0
            .groups
            .iter()
            .any(|g| g.group_id == group_id && g.group_role == lab_core::GroupRole::Manager)
    }

    /// How this request authenticated.
    pub const fn auth_method(&self) -> &AuthMethod {
        &self.1
    }

    /// Active DB session UUID when authenticated via a local/OIDC session cookie.
    pub const fn session_id(&self) -> Option<Uuid> {
        match &self.1 {
            AuthMethod::LocalSession { session_id } => Some(*session_id),
            _ => None,
        }
    }

    /// Require a human browser session (local/OIDC cookie, Cloudflare Access, or dev/test mode);
    /// refuses Bearer API tokens.
    pub fn require_human_session(&self) -> LabResult<()> {
        match &self.1 {
            AuthMethod::ApiToken(_) => Err(LabError::forbidden(
                "API tokens cannot access this endpoint",
                Some("Sign in through the Testlab web portal instead."),
            )),
            AuthMethod::LocalSession { .. } | AuthMethod::CloudflareAccess | AuthMethod::Dev => {
                Ok(())
            }
        }
    }

    /// Server-enforced machine-name prefix for Bearer API tokens, if set.
    pub fn machine_prefix(&self) -> Option<&str> {
        match &self.1 {
            AuthMethod::ApiToken(claims) => claims.machine_prefix.as_deref(),
            _ => None,
        }
    }

    /// Server-enforced `secret_ref` allowlist for Bearer API tokens, if set.
    pub fn allowed_secret_refs(&self) -> Option<&[String]> {
        match &self.1 {
            AuthMethod::ApiToken(claims) => claims.allowed_secret_refs.as_deref(),
            _ => None,
        }
    }

    /// Enforce a Bearer API token's `allowed_secret_refs` allowlist before looking up or
    /// decrypting any vault secret.
    ///
    /// - Human sessions and tokens with `allowed_secret_refs == None` pass this check (still
    ///   subject to manifest `allow_type_secret == true` and machine/OS scope checks).
    /// - Tokens with `allowed_secret_refs == Some(refs)` may only inject `secret_ref`s listed in
    ///   `refs` (`Some([])` denies all `type_secret` calls).
    pub fn check_secret_ref_allowed(&self, secret_ref: &str) -> LabResult<()> {
        if let AuthMethod::ApiToken(claims) = &self.1
            && let Some(allowed) = &claims.allowed_secret_refs
            && !allowed.iter().any(|r| r == secret_ref)
        {
            return Err(LabError::forbidden(
                format!(
                    "API token '{}' is not permitted to inject secret '{secret_ref}'",
                    claims.name
                ),
                Some(
                    "Include this secret_ref in the token's allowed_secret_refs allowlist, or use a token permitted to inject it.",
                ),
            ));
        }
        Ok(())
    }

    /// Enforce API token machine prefix and imported-machine refusal on an existing machine.
    pub fn check_machine_prefix(&self, m: &Machine) -> LabResult<()> {
        if let AuthMethod::ApiToken(claims) = &self.1 {
            if m.imported {
                return Err(LabError::forbidden(
                    format!(
                        "{} is an imported machine and cannot be accessed with an API token",
                        m.name
                    ),
                    Some("Use a Testlab-created machine, or sign in through the web portal."),
                ));
            }
            if let Some(prefix) = &claims.machine_prefix
                && !m.name.starts_with(prefix)
            {
                return Err(LabError::forbidden(
                    format!(
                        "API token '{}' is restricted to machines starting with '{prefix}'",
                        claims.name
                    ),
                    Some(&format!(
                        "Target a machine whose name starts with '{prefix}'."
                    )),
                ));
            }
        }
        Ok(())
    }

    /// Enforce API token machine prefix when creating or renaming a machine.
    pub fn check_create_name(&self, name: &str) -> LabResult<()> {
        if let AuthMethod::ApiToken(claims) = &self.1
            && let Some(prefix) = &claims.machine_prefix
            && !name.starts_with(prefix)
        {
            return Err(LabError::forbidden(
                format!(
                    "API token '{}' can only create or rename machines starting with '{prefix}'",
                    claims.name
                ),
                Some(&format!("Choose a machine name starting with '{prefix}'.")),
            ));
        }
        Ok(())
    }

    /// Enforce API token restrictions when deleting a base image:
    /// - Catalog/built-in images (`img.custom.is_none()`) can never be deleted with a Bearer token
    ///   (even an admin token).
    /// - When `machine_prefix` is set on the token, only custom images whose name starts with that
    ///   prefix may be deleted.
    pub fn check_delete_image(&self, img: &Image) -> LabResult<()> {
        if let AuthMethod::ApiToken(claims) = &self.1 {
            if img.custom.is_none() {
                return Err(LabError::forbidden(
                    format!(
                        "API tokens can only delete custom base images (\"{}\" is a catalog image)",
                        img.name
                    ),
                    Some("Sign in through the Testlab web portal to manage catalog images."),
                ));
            }
            if let Some(prefix) = &claims.machine_prefix
                && !img.name.starts_with(prefix)
            {
                return Err(LabError::forbidden(
                    format!(
                        "API token '{}' can only delete custom images starting with '{prefix}'",
                        claims.name
                    ),
                    Some(&format!(
                        "Target a custom image whose name starts with '{prefix}'."
                    )),
                ));
            }
        }
        Ok(())
    }

    /// Enrich an audit log `detail_json` object with `auth_method` (and token/MCP metadata when applicable).
    pub fn audit_detail(&self, mut detail: Value) -> Value {
        if let Some(obj) = detail.as_object_mut() {
            obj.insert("auth_method".into(), self.1.audit_label().into());
            if let AuthMethod::ApiToken(claims) = &self.1 {
                obj.insert("token_id".into(), claims.id.to_string().into());
                obj.insert("token_name".into(), claims.name.clone().into());
            }
            if let Some(client) = &self.2 {
                obj.insert("mcp_client".into(), client.clone().into());
            }
        }
        detail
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

/// Determine the required [`TokenScope`] for a `/api/*` request when authenticated via a Bearer
/// API token, or `Err(LabError::Forbidden)` if the route is hard-blocked for all API tokens.
pub fn check_api_token_route(
    method: &Method,
    raw_path: &str,
    claims: &TokenClaims,
) -> LabResult<()> {
    let path = raw_path.strip_prefix("/api").unwrap_or(raw_path);
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    let blocked = || {
        Err(LabError::forbidden(
            "API tokens cannot access this endpoint",
            Some("Sign in through the Testlab web portal instead."),
        ))
    };

    // Either a single required scope or a slice of acceptable scopes (e.g. sanitized pack
    // discovery is allowed for `lab:read` OR `lab:packs` per §9.7).
    let allowed_scopes: Option<&[TokenScope]> = match (method.as_str(), segs.as_slice()) {
        // Active user directory and read-only group discovery (`lab:read`) — matched before the
        // blanket `/users` / mutation blocks below.
        ("GET", ["users", "directory"] | ["groups"] | ["groups", _] | ["groups", _, "members"]) => {
            Some(&[TokenScope::Read])
        }

        // Hard-blocked routes (never allowed for Bearer tokens, even for admins).
        // Includes §8.1 + ADR-0008 §9.7 compute node admin mutations, ADR-0006 HITL human
        // takeover/resume, recording playback/deletion, group mutations, ownership transfer,
        // and pack/profile/runbook authoring, import, export, GitOps sync, artifact upload/download,
        // and secret reveal.
        (
            _,
            [
                "auth" | "tokens" | "users" | "team" | "settings" | "audit" | "webhooks" | "system",
                ..,
            ]
            | ["nodes", "join-tokens", ..]
            | ["packs" | "images", "uploads", ..],
        )
        | ("GET" | "PATCH", ["host", "retention"])
        | ("PATCH", ["host"] | ["host", "lifecycle"] | ["images", _])
        | (
            "POST" | "PATCH" | "DELETE" | "PUT",
            [
                "nodes" | "groups" | "packs" | "pack-profiles" | "runbooks",
                ..,
            ],
        )
        | (
            "GET",
            ["packs" | "runbooks", _, "export"]
            | ["machines", _, "login" | "audit"]
            | ["console", "ws"]
            | ["recordings", _, "stream"]
            | ["images", "logs", _],
        )
        | (
            "POST",
            ["host", "retention", "run"]
            | [
                "machines",
                _,
                "console" | "archive" | "restore" | "transfer",
            ]
            | ["machines", _, "hitl", _, "takeover" | "resume"]
            | ["images", "download" | "register" | "build" | "restore"]
            | ["images", _, "backup"]
            | ["images", "builds", _, "console"],
        )
        | ("DELETE", ["recordings", _])
        | ("PUT", ["me", "tour"]) => return blocked(),

        // Guest inspection, execution, CUA input, HITL request, and headless recording (`lab:guest`).
        (
            "POST",
            [
                "machines",
                _,
                "exec" | "unlock" | "keys" | "mouse" | "release-inputs" | "ui-tree"
                | "focus-window" | "act" | "wait-for" | "clipboard" | "type-secret",
            ]
            | ["machines", _, "files", "push" | "pull"]
            | ["machines", _, "hitl", "request"]
            | ["machines", _, "recordings", "headless", "start" | "stop"],
        )
        | ("GET", ["machines", _, "screenshot"]) => Some(&[TokenScope::Guest]),

        // Curated software packs, runbooks & verifier runbook execution (`lab:packs`).
        (
            "POST",
            [
                "machines",
                _,
                "packs",
                _,
                "install" | "uninstall" | "check" | "logs" | "guided-step" | "guided-complete",
            ]
            | ["machines", _, "packs", _, "actions", _]
            | ["machines", _, "runbooks", _, "run"]
            | ["machines", _, "verify-runbook"],
        )
        | (
            "GET",
            ["machines", _, "packs", _, "logs", _]
            | ["machines", _, "runbooks", "runs" | "bundles", _],
        ) => Some(&[TokenScope::Packs]),

        // Sanitized pack, profile, runbook & machine-pack discovery (`lab:read` OR `lab:packs`, §9.7).
        (
            "GET",
            ["packs" | "pack-profiles" | "runbooks"]
            | ["packs" | "pack-profiles" | "runbooks", _]
            | ["machines", _, "packs"],
        ) => Some(&[TokenScope::Read, TokenScope::Packs]),

        // VM lifecycle, snapshots, base image creation, network shaping (`lab:vm`).
        (
            "POST",
            ["machines"]
            | ["machines", "batch"]
            | [
                "machines",
                _,
                "start" | "stop" | "hibernate" | "reboot" | "resize" | "clone" | "snapshots"
                | "make-image" | "media" | "move",
            ]
            | ["machines", _, "media", "eject"]
            | ["machines", _, "snapshots", _, "revert"]
            | ["jobs", _, "cancel"],
        )
        | ("PATCH" | "DELETE", ["machines", _])
        | ("DELETE", ["machines", _, "snapshots", _] | ["images", _])
        | ("PUT", ["machines", _, "expiry" | "keep-running" | "network"]) => {
            Some(&[TokenScope::Vm])
        }

        // Read-only discovery & inspection (`lab:read`).
        ("POST", ["machines", _, "wait-guest"])
        | (
            "GET",
            [
                "me" | "metrics" | "nodes" | "network-conditions" | "machines" | "jobs" | "events"
                | "catalog" | "images" | "openapi.json",
            ]
            | ["me", "tour"]
            | ["host", "capacity" | "lifecycle"]
            | ["nodes", "update-policy" | "releases"]
            | ["nodes" | "machines" | "jobs", _]
            | ["nodes", _, "metrics"]
            | [
                "machines",
                _,
                "snapshots" | "recordings" | "jobs" | "hitl" | "trajectory" | "media" | "metrics",
            ]
            | ["machines", _, "hitl", _]
            | ["recordings", _, "trajectory"]
            | ["jobs", _, "log"],
        ) => Some(&[TokenScope::Read]),

        // Default-deny for any other route when using an API token.
        _ => None,
    };

    let Some(scopes) = allowed_scopes else {
        return blocked();
    };
    if !scopes.iter().any(|s| claims.scopes.contains(s)) {
        let primary = scopes[0];
        return Err(LabError::forbidden(
            format!(
                "API token '{}' lacks required scope '{primary}'",
                claims.name
            ),
            Some(&format!("Create a token with the '{primary}' scope.")),
        ));
    }
    Ok(())
}

/// Rate-limit bucket selected for `POST /api/*` routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PostRateLimitBucket {
    MachineCreate,
    GuestExec,
    GuestInput,
}

/// Classify a normalized `/api/*`-stripped `POST` path into its rate-limit bucket and optional
/// target machine ID (so high-frequency guest actions are scoped per `(actor, machine)` rather
/// than starving unrelated machines under multi-agent load).
///
/// `GET /machines/{id}/screenshot` is intentionally excluded (unthrottled).
pub(crate) fn classify_post_rate_limit(
    norm_path: &str,
) -> Option<(PostRateLimitBucket, Option<&str>)> {
    if norm_path == "/machines"
        || norm_path == "/machines/batch"
        || (norm_path.starts_with("/machines/") && norm_path.ends_with("/clone"))
    {
        return Some((PostRateLimitBucket::MachineCreate, None));
    }
    let rest = norm_path.strip_prefix("/machines/")?;
    let (id, action) = rest.split_once('/')?;
    match action {
        "exec" | "unlock" => Some((PostRateLimitBucket::GuestExec, Some(id))),
        "mouse" | "keys" | "release-inputs" | "ui-tree" | "focus-window" | "act" | "wait-for"
        | "clipboard" | "type-secret" => Some((PostRateLimitBucket::GuestInput, Some(id))),
        _ => None,
    }
}

/// Build the per-actor (and per-machine when `machine_id` is present) rate-limit key.
pub(crate) fn post_rate_limit_key(actor_key: &str, machine_id: Option<&str>) -> String {
    match machine_id {
        Some(mid) => format!("{actor_key}:{mid}"),
        None => actor_key.to_owned(),
    }
}

/// Returns the lowercase `lab_<8hex>` prefix only when `raw_token` has the exact syntactic shape
/// of a generated 256-bit API token (`lab_<8hex>_<43-char base64url>`).
pub(crate) fn plausible_api_token_prefix(raw_token: &str) -> Option<String> {
    let trimmed = raw_token.trim();
    let prefix = db::extract_token_prefix(trimmed, "lab_")?;
    let (_, body) = trimmed.strip_prefix("lab_")?.split_once('_')?;
    if body.len() == 43
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some(prefix)
    } else {
        None
    }
}

/// Subscribe synchronously to revocation events for `user` across ALL authentication methods:
/// - `SessionRevocation::User(user.0.id)` terminates live sessions for local, Cloudflare Access,
///   API token, and dev users (e.g. account disablement or role demotion).
/// - `SessionRevocation::Session(sid)` and `UserExcept` apply to `AuthMethod::LocalSession`.
/// - Token revocation events (`db::subscribe_token_revocations`) terminate live streams for
///   `AuthMethod::ApiToken` immediately when the token is revoked.
///
/// Subscribing synchronously before yielding eliminates any race window between handler setup
/// and stream/WebSocket startup; broadcast lag fails closed and ends the stream.
pub fn watch_auth_revoked(
    st: &AppState,
    user: &CurrentUser,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    let user_id = user.0.id;
    let session_id = user.session_id();
    let token_id = match user.auth_method() {
        AuthMethod::ApiToken(claims) => Some(claims.id),
        _ => None,
    };
    let mut session_rx = st.session_revocations.subscribe();
    let mut token_rx = token_id.map(|_| db::subscribe_token_revocations());
    async move {
        use tokio::sync::broadcast::error::RecvError;

        let wait_session = async {
            loop {
                match session_rx.recv().await {
                    Ok(ev) => {
                        let matched = match ev {
                            crate::auth_local::SessionRevocation::User(uid) => uid == user_id,
                            crate::auth_local::SessionRevocation::Session(sid) => {
                                session_id == Some(sid)
                            }
                            crate::auth_local::SessionRevocation::UserExcept {
                                user_id: uid,
                                keep_session_id,
                            } => {
                                uid == user_id
                                    && match (session_id, keep_session_id) {
                                        (Some(sid), Some(keep)) => sid != keep,
                                        (Some(_), None) => true,
                                        (None, _) => false,
                                    }
                            }
                        };
                        if matched {
                            return;
                        }
                    }
                    Err(RecvError::Lagged(_)) => return,
                    Err(RecvError::Closed) => std::future::pending::<()>().await,
                }
            }
        };

        let wait_token = async {
            let Some(tid) = token_id else {
                return std::future::pending::<()>().await;
            };
            let Some(rx) = token_rx.as_mut() else {
                return std::future::pending::<()>().await;
            };
            loop {
                match rx.recv().await {
                    Ok(revoked_id) if revoked_id == tid => return,
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => return,
                    Err(RecvError::Closed) => std::future::pending::<()>().await,
                }
            }
        };

        tokio::select! {
            () = wait_session => {}
            () = wait_token => {}
        }
    }
}

/// Returns `true` only when the session cookie carries a syntactically plausible 256-bit
/// URL-safe base64 session token (43 chars), rejecting trivial dummy values like `x` before
/// invoking DB/JWKS auth under IP lockout.
fn has_plausible_session_cookie(headers: &HeaderMap, allow_insecure_lan_cookie: bool) -> bool {
    crate::auth_local::extract_session_cookie(headers, allow_insecure_lan_cookie).is_some_and(|v| {
        v.len() == 43
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// Returns `true` when Cloudflare Access is enabled and the request carries a syntactically
/// plausible 3-segment JWT in `Cf-Access-Jwt-Assertion`.
fn has_plausible_cf_jwt(headers: &HeaderMap, cf_enabled: bool) -> bool {
    if !cf_enabled {
        return false;
    }
    headers
        .get(CF_ACCESS_JWT_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|jwt| {
            let mut parts = jwt.split('.');
            matches!(
                (parts.next(), parts.next(), parts.next(), parts.next()),
                (Some(a), Some(b), Some(c), None)
                    if !a.is_empty() && !b.is_empty() && !c.is_empty()
            )
        })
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
    let cf_enabled = st.config.auth.cloudflare_access.is_some();
    let ip_key = resolve_client_ip(peer, req.headers(), &st.trusted_proxies, cf_enabled);

    let raw_bearer = extract_bearer(req.headers());
    let bearer_prefix = raw_bearer.and_then(plausible_api_token_prefix);
    let bearer_prefix_key = bearer_prefix
        .as_deref()
        .map(|p| format!("api-prefix:{ip_key}:{p}"));
    if let Some(ref pk) = bearer_prefix_key
        && let Some(retry) = st.ratelimit.auth_failures.is_limited(pk)
    {
        return Ok(rate_limited_response(
            retry,
            "Too many failed authentication attempts",
        ));
    }

    let limited_retry = st.ratelimit.auth_failures.is_limited(&ip_key);
    let has_auth_header = req.headers().contains_key(header::AUTHORIZATION);
    let lockout_probe_key = limited_retry.map(|_| {
        if has_auth_header {
            format!("api-lockout:{ip_key}")
        } else {
            format!("browser-lockout:{ip_key}")
        }
    });
    if let Some(retry) = limited_retry {
        // Keep unauthenticated and malformed Bearer brute-force traffic hard-blocked by IP
        // lockout, while allowing already signed-in browser sessions (256-bit session cookie or
        // Cloudflare Access JWT) or syntactically plausible 256-bit `lab_...` API tokens to
        // authenticate so another device/tab behind the same NAT cannot lock out an active user
        // or agent. Bogus probes during lockout are capped tightly via `lockout_probe_key` and
        // per-prefix buckets.
        let has_cookie = !has_auth_header
            && has_plausible_session_cookie(
                req.headers(),
                st.config.auth.local.allow_insecure_lan_cookie,
            );
        let has_cf_jwt = !has_auth_header && has_plausible_cf_jwt(req.headers(), cf_enabled);
        let has_plausible_bearer = has_auth_header && bearer_prefix.is_some();
        let probe_limited = lockout_probe_key
            .as_deref()
            .and_then(|k| st.ratelimit.auth_failures.is_limited(k))
            .is_some();
        if (!has_cookie && !has_cf_jwt && !has_plausible_bearer) || probe_limited {
            return Ok(rate_limited_response(
                retry,
                "Too many failed authentication attempts",
            ));
        }
    }

    let Some((resolved, preloaded_user)) = st.auth.identify_with_user(peer, req.headers()).await?
    else {
        if let Some(ref pk) = bearer_prefix_key {
            let _ = st.ratelimit.auth_failures.check(pk);
        }
        if let Some(retry) = limited_retry {
            // Penalize failed plausible-credential probes during IP lockout (2 tokens -> max 5
            // probes/60s) so even syntactically valid fake cookies/JWTs/tokens cannot hammer DB.
            if let Some(ref probe_key) = lockout_probe_key {
                let _ = st.ratelimit.auth_failures.check(probe_key);
                let _ = st.ratelimit.auth_failures.check(probe_key);
            }
            return Ok(rate_limited_response(
                retry,
                "Too many failed authentication attempts",
            ));
        }
        let _ = st.ratelimit.auth_failures.check(&ip_key);
        return Err(AppError::unauthenticated());
    };

    if let AuthMethod::ApiToken(ref claims) = resolved.method {
        check_api_token_route(req.method(), req.uri().path(), claims)?;
    }

    // Avoid redundant `upsert_user` + `is_user_disabled` round-trips when `ApiTokenAuth` already
    // loaded and verified `UserAuthRecord`, or when `LocalSessionAuth` already verified the user
    // exists and is enabled.
    let (user, created) = if let Some(user) = preloaded_user {
        (user, false)
    } else if matches!(resolved.method, AuthMethod::LocalSession { .. }) {
        if let Some(user) = db::get_user_by_login(&st.db, &resolved.identity.login).await? {
            (user, false)
        } else {
            let (u, c) = db::upsert_user(
                &st.db,
                &resolved.identity.login,
                &resolved.identity.display_name,
            )
            .await?;
            if db::is_user_disabled(&st.db, u.id).await? {
                return Err(LabError::forbidden(
                    "This account has been disabled",
                    Some("Contact your Testlab administrator."),
                )
                .into());
            }
            (u, c)
        }
    } else {
        let (u, c) = db::upsert_user(
            &st.db,
            &resolved.identity.login,
            &resolved.identity.display_name,
        )
        .await?;
        if db::is_user_disabled(&st.db, u.id).await? {
            return Err(LabError::forbidden(
                "This account has been disabled",
                Some("Contact your Testlab administrator."),
            )
            .into());
        }
        (u, c)
    };
    if created && user.role == Role::Admin {
        // The very first user: adopt existing backend VMs now (they need an admin owner),
        // so they're already listed on this person's first page load.
        tracing::info!(login = %user.login, "first user signed in; made admin");
        if let Err(e) = crate::reconciler::reconcile_once(&st).await {
            tracing::warn!(error = %e, "initial reconcile failed");
        }
    }

    // Per-actor rate limits on expensive mutations.
    let actor_key = match &resolved.method {
        AuthMethod::ApiToken(c) => format!("tok:{}", c.id),
        _ => format!("usr:{}", user.id),
    };
    let path = req.uri().path();
    let norm_path = path.strip_prefix("/api").unwrap_or(path);
    if *req.method() == Method::POST {
        match classify_post_rate_limit(norm_path) {
            Some((PostRateLimitBucket::MachineCreate, mid)) => {
                let key = post_rate_limit_key(&actor_key, mid);
                if let Err(retry) = st.ratelimit.machine_create.check(&key) {
                    return Ok(rate_limited_response(
                        retry,
                        "Too many machine creation requests",
                    ));
                }
            }
            Some((PostRateLimitBucket::GuestExec, mid)) => {
                let key = post_rate_limit_key(&actor_key, mid);
                if let Err(retry) = st.ratelimit.guest_exec.check(&key) {
                    return Ok(rate_limited_response(
                        retry,
                        "Too many guest execution requests",
                    ));
                }
            }
            Some((PostRateLimitBucket::GuestInput, mid)) => {
                let key = post_rate_limit_key(&actor_key, mid);
                if let Err(retry) = st.ratelimit.guest_input.check(&key) {
                    return Ok(rate_limited_response(
                        retry,
                        "Too many guest interaction requests",
                    ));
                }
            }
            None => {}
        }
    }

    req.extensions_mut()
        .insert(CurrentUser::new(user, resolved.method));
    Ok(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{sign_rs256_jwt as sign_jwt, test_rsa_keypair};
    use axum::http::StatusCode;

    fn cf_auth(kid: &str, jwk: RsaPublicKeyJwk) -> CloudflareAccessAuth {
        let mut keys = HashMap::new();
        keys.insert(kid.to_owned(), jwk);
        CloudflareAccessAuth::with_static_keys(
            CloudflareAccessConfig {
                team_domain: "your-team.cloudflareaccess.com".into(),
                aud: vec!["aud-web-123".into()],
                allowed_emails: vec!["isaac@example.com".into()],
            },
            keys,
        )
    }

    #[tokio::test]
    async fn cloudflare_access_jwt_validation_cases() {
        let (kp, jwk) = test_rsa_keypair();
        let auth = cf_auth("k1", jwk);
        let now = OffsetDateTime::now_utc().unix_timestamp();

        // Valid human JWT succeeds.
        let jwt = sign_jwt(
            &kp,
            &serde_json::json!({ "alg": "RS256", "kid": "k1" }),
            &serde_json::json!({
                "iss": "https://your-team.cloudflareaccess.com",
                "aud": ["aud-web-123"],
                "exp": now + 300,
                "iat": now - 10,
                "type": "app",
                "sub": "user-sub-1",
                "email": "Isaac@Example.com",
            }),
        );
        let res = auth.verify_jwt(&jwt).await.unwrap().unwrap();
        assert_eq!(res.identity.login, "isaac@example.com");
        assert_eq!(res.method, AuthMethod::CloudflareAccess);

        // Service Token JWT (sub: "", no email, only common_name) is rejected as None (401).
        let svc_jwt = sign_jwt(
            &kp,
            &serde_json::json!({ "alg": "RS256", "kid": "k1" }),
            &serde_json::json!({
                "iss": "https://your-team.cloudflareaccess.com",
                "aud": ["aud-web-123"],
                "exp": now + 300,
                "iat": now - 10,
                "type": "app",
                "sub": "",
                "common_name": "client-id.access",
            }),
        );
        assert!(auth.verify_jwt(&svc_jwt).await.unwrap().is_none());

        // Valid JWT for an unlisted email returns 403 Forbidden (not 401).
        let stranger_jwt = sign_jwt(
            &kp,
            &serde_json::json!({ "alg": "RS256", "kid": "k1" }),
            &serde_json::json!({
                "iss": "https://your-team.cloudflareaccess.com",
                "aud": ["aud-web-123"],
                "exp": now + 300,
                "iat": now - 10,
                "type": "app",
                "sub": "stranger-1",
                "email": "mallory@example.com",
            }),
        );
        let err = auth.verify_jwt(&stranger_jwt).await.unwrap_err();
        assert_eq!(err.code(), "forbidden");

        // Wrong aud rejected.
        let wrong_aud = sign_jwt(
            &kp,
            &serde_json::json!({ "alg": "RS256", "kid": "k1" }),
            &serde_json::json!({
                "iss": "https://your-team.cloudflareaccess.com",
                "aud": ["other-aud"],
                "exp": now + 300,
                "iat": now - 10,
                "type": "app",
                "sub": "u1",
                "email": "isaac@example.com",
            }),
        );
        assert!(auth.verify_jwt(&wrong_aud).await.unwrap().is_none());

        // Expired JWT rejected.
        let expired = sign_jwt(
            &kp,
            &serde_json::json!({ "alg": "RS256", "kid": "k1" }),
            &serde_json::json!({
                "iss": "https://your-team.cloudflareaccess.com",
                "aud": ["aud-web-123"],
                "exp": now - 120,
                "iat": now - 300,
                "type": "app",
                "sub": "u1",
                "email": "isaac@example.com",
            }),
        );
        assert!(auth.verify_jwt(&expired).await.unwrap().is_none());

        // alg=none unsigned JWT rejected.
        let unsigned = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"none","kid":"k1"}"#),
            URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&serde_json::json!({
                    "iss": "https://your-team.cloudflareaccess.com",
                    "aud": ["aud-web-123"],
                    "exp": now + 300,
                    "iat": now - 10,
                    "type": "app",
                    "sub": "u1",
                    "email": "isaac@example.com",
                }))
                .unwrap()
            )
        );
        assert!(auth.verify_jwt(&unsigned).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn concurrent_cold_start_coalesces_single_jwks_fetch() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::Router;
        use axum::routing::get;

        let (kp, jwk) = test_rsa_keypair();
        let jwks_body = serde_json::json!({
            "keys": [{
                "kty": "RSA",
                "kid": "k1",
                "n": URL_SAFE_NO_PAD.encode(&jwk.n),
                "e": URL_SAFE_NO_PAD.encode(&jwk.e),
            }]
        })
        .to_string();

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let body_clone = jwks_body.clone();
        let app = Router::new().route(
            "/cdn-cgi/access/certs",
            get(move || {
                let hits = hits_clone.clone();
                let body = body_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    // Simulate real HTTPS latency so concurrent callers pile up while in flight.
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    ([(header::CONTENT_TYPE, "application/json")], body)
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let auth = Arc::new(CloudflareAccessAuth::with_jwks_url(
            CloudflareAccessConfig {
                team_domain: "your-team.cloudflareaccess.com".into(),
                aud: vec!["aud-web-123".into()],
                allowed_emails: vec!["isaac@example.com".into()],
            },
            format!("http://{addr}/cdn-cgi/access/certs"),
        ));

        let now = OffsetDateTime::now_utc().unix_timestamp();
        let jwt = sign_jwt(
            &kp,
            &serde_json::json!({ "alg": "RS256", "kid": "k1" }),
            &serde_json::json!({
                "iss": "https://your-team.cloudflareaccess.com",
                "aud": ["aud-web-123"],
                "exp": now + 300,
                "iat": now - 10,
                "type": "app",
                "sub": "user-123",
                "email": "isaac@example.com",
            }),
        );

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let auth = auth.clone();
            let jwt = jwt.clone();
            tasks.push(tokio::spawn(async move { auth.verify_jwt(&jwt).await }));
        }

        for task in tasks {
            let resolved = task
                .await
                .unwrap()
                .expect("verify_jwt should not error")
                .expect("concurrent cold-start caller must not return None (401)");
            assert_eq!(resolved.identity.login, "isaac@example.com");
            assert_eq!(resolved.method, AuthMethod::CloudflareAccess);
        }

        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "all concurrent cold-start callers must coalesce onto a single JWKS fetch"
        );
        server.abort();
    }

    #[test]
    fn token_route_policy_blocks_admin_and_enforces_scopes() {
        let all_scopes = TokenClaims {
            id: Uuid::new_v4(),
            name: "test".into(),
            token_prefix: "lab_12345678".into(),
            scopes: TokenScope::ALL.to_vec(),
            machine_prefix: None,
            allowed_secret_refs: None,
        };
        // Hard-blocked even with all scopes.
        for (m, p) in [
            (Method::GET, "/tokens"),
            (Method::POST, "/tokens"),
            (Method::GET, "/users"),
            (Method::GET, "/audit"),
            (Method::PATCH, "/host"),
            (Method::POST, "/agent-profiles/1/reveal-code"),
            (Method::GET, "/machines/1/login"),
            (Method::GET, "/machines/1/audit"),
            (Method::POST, "/machines/1/console"),
            (Method::POST, "/images/builds/1/console"),
            (Method::GET, "/console/ws"),
            (Method::GET, "/recordings/1/stream"),
            (Method::DELETE, "/recordings/1"),
            (Method::POST, "/machines/1/archive"),
            (Method::POST, "/images/download"),
            (Method::GET, "/webhooks"),
            (Method::POST, "/webhooks"),
            (Method::POST, "/webhooks/1/test"),
            (Method::GET, "/host/retention"),
            (Method::PATCH, "/host/retention"),
            (Method::POST, "/host/retention/run"),
            (Method::POST, "/nodes/n1/doctor"),
            (Method::POST, "/nodes/n1/cache/evict"),
            (Method::GET, "/system/health"),
        ] {
            assert!(
                check_api_token_route(&m, p, &all_scopes).is_err(),
                "{m} {p} must be hard-blocked for API tokens"
            );
        }

        // Read-only token can read, cannot create VM or exec.
        let read_only = TokenClaims {
            scopes: vec![TokenScope::Read],
            ..all_scopes.clone()
        };
        assert!(check_api_token_route(&Method::GET, "/machines", &read_only).is_ok());
        assert!(check_api_token_route(&Method::GET, "/nodes", &read_only).is_ok());
        assert!(check_api_token_route(&Method::GET, "/nodes/n1/metrics", &read_only).is_ok());
        assert!(check_api_token_route(&Method::GET, "/machines/1/metrics", &read_only).is_ok());
        assert!(check_api_token_route(&Method::GET, "/metrics", &read_only).is_ok());
        assert!(check_api_token_route(&Method::GET, "/machines/1/recordings", &read_only).is_ok());
        assert!(check_api_token_route(&Method::GET, "/machines/1/jobs", &read_only).is_ok());
        assert!(check_api_token_route(&Method::POST, "/machines", &read_only).is_err());
        assert!(check_api_token_route(&Method::POST, "/machines/1/move", &read_only).is_err());
        assert!(check_api_token_route(&Method::POST, "/machines/1/hibernate", &read_only).is_err());
        assert!(check_api_token_route(&Method::POST, "/machines/1/exec", &read_only).is_err());

        // VM scope allows lifecycle actions including hibernate and cross-node move.
        let vm_only = TokenClaims {
            scopes: vec![TokenScope::Vm],
            ..all_scopes.clone()
        };
        assert!(check_api_token_route(&Method::POST, "/machines/1/hibernate", &vm_only).is_ok());
        assert!(check_api_token_route(&Method::POST, "/machines/1/move", &vm_only).is_ok());

        // Guest scope allows exec/screenshot/files/unlock/keys/CUA routes.
        let guest_only = TokenClaims {
            scopes: vec![TokenScope::Guest],
            ..all_scopes.clone()
        };
        for (m, p) in [
            (Method::POST, "/machines/1/exec"),
            (Method::GET, "/machines/1/screenshot"),
            (Method::POST, "/machines/1/unlock"),
            (Method::POST, "/machines/1/keys"),
            (Method::POST, "/machines/1/mouse"),
            (Method::POST, "/machines/1/release-inputs"),
            (Method::POST, "/machines/1/ui-tree"),
            (Method::POST, "/machines/1/focus-window"),
            (Method::POST, "/machines/1/act"),
            (Method::POST, "/machines/1/wait-for"),
            (Method::POST, "/machines/1/clipboard"),
            (Method::POST, "/machines/1/type-secret"),
            (Method::POST, "/machines/1/hitl/request"),
            (Method::POST, "/machines/1/recordings/headless/start"),
            (Method::POST, "/machines/1/recordings/headless/stop"),
        ] {
            assert!(
                check_api_token_route(&m, p, &guest_only).is_ok(),
                "{m} {p} should allow TokenScope::Guest"
            );
            assert!(
                check_api_token_route(&m, p, &read_only).is_err(),
                "{m} {p} must reject TokenScope::Read"
            );
        }

        // HITL takeover/resume remain human cookie-only (403 even with all scopes).
        for p in [
            "/machines/1/hitl/abc/takeover",
            "/machines/1/hitl/abc/resume",
        ] {
            assert!(
                check_api_token_route(&Method::POST, p, &all_scopes).is_err(),
                "POST {p} must be hard-blocked for API tokens"
            );
        }

        // HITL read & trajectory routes require TokenScope::Read.
        for p in [
            "/machines/1/hitl",
            "/machines/1/hitl/abc",
            "/machines/1/trajectory",
            "/recordings/abc/trajectory",
        ] {
            assert!(
                check_api_token_route(&Method::GET, p, &read_only).is_ok(),
                "GET {p} should allow TokenScope::Read"
            );
            assert!(
                check_api_token_route(&Method::GET, p, &guest_only).is_err(),
                "GET {p} must reject TokenScope::Guest without Read"
            );
        }

        // DELETE /images/{id} requires TokenScope::Vm (while PATCH /images/{id} & POST /images/download stay blocked).
        let vm_only = TokenClaims {
            scopes: vec![TokenScope::Vm],
            ..all_scopes.clone()
        };
        assert!(check_api_token_route(&Method::DELETE, "/images/1", &vm_only).is_ok());
        assert!(check_api_token_route(&Method::DELETE, "/images/1", &read_only).is_err());
        assert!(check_api_token_route(&Method::PATCH, "/images/1", &all_scopes).is_err());
        assert!(check_api_token_route(&Method::POST, "/images/download", &all_scopes).is_err());

        // Out-of-band verifier runbook requires TokenScope::Packs.
        let packs_only = TokenClaims {
            scopes: vec![TokenScope::Packs],
            ..all_scopes
        };
        assert!(
            check_api_token_route(&Method::POST, "/machines/1/verify-runbook", &packs_only).is_ok()
        );
        assert!(
            check_api_token_route(&Method::POST, "/machines/1/verify-runbook", &guest_only)
                .is_err()
        );
        assert!(
            check_api_token_route(&Method::POST, "/machines/1/verify-runbook", &read_only).is_err()
        );

        // Node updates & hosted releases: GET update-policy/releases allow lab:read;
        // all mutating update/rollout/release endpoints are hard-blocked (403) for all tokens.
        assert!(check_api_token_route(&Method::GET, "/nodes/update-policy", &read_only).is_ok());
        assert!(check_api_token_route(&Method::GET, "/nodes/releases", &read_only).is_ok());
        assert!(check_api_token_route(&Method::GET, "/nodes/update-policy", &guest_only).is_err());
        assert!(check_api_token_route(&Method::GET, "/nodes/releases", &guest_only).is_err());
        let all_again = TokenClaims {
            scopes: vec![
                TokenScope::Read,
                TokenScope::Vm,
                TokenScope::Packs,
                TokenScope::Guest,
            ],
            ..packs_only
        };
        for (m, p) in [
            (Method::PATCH, "/nodes/update-policy"),
            (Method::POST, "/nodes/kvm-1/update"),
            (Method::POST, "/nodes/updates/rollout"),
            (Method::POST, "/nodes/updates/rollout/pause"),
            (Method::POST, "/nodes/updates/rollout/resume"),
            (Method::POST, "/nodes/updates/rollout/cancel"),
            (Method::POST, "/nodes/releases"),
            (
                Method::DELETE,
                "/nodes/releases/0.4.0/x86_64-unknown-linux-gnu",
            ),
        ] {
            assert!(
                check_api_token_route(&m, p, &all_again).is_err(),
                "{m} {p} must be blocked for all API tokens"
            );
        }
    }

    #[test]
    fn post_rate_limit_splits_guest_exec_and_guest_input_buckets() {
        assert_eq!(
            classify_post_rate_limit("/machines"),
            Some((PostRateLimitBucket::MachineCreate, None))
        );
        assert_eq!(
            classify_post_rate_limit("/machines/batch"),
            Some((PostRateLimitBucket::MachineCreate, None))
        );
        assert_eq!(
            classify_post_rate_limit("/machines/m1/clone"),
            Some((PostRateLimitBucket::MachineCreate, None))
        );
        for p in ["/machines/m1/exec", "/machines/m1/unlock"] {
            assert_eq!(
                classify_post_rate_limit(p),
                Some((PostRateLimitBucket::GuestExec, Some("m1"))),
                "{p}"
            );
        }
        for p in [
            "/machines/m1/mouse",
            "/machines/m1/keys",
            "/machines/m1/release-inputs",
            "/machines/m1/ui-tree",
            "/machines/m1/focus-window",
            "/machines/m1/act",
            "/machines/m1/wait-for",
            "/machines/m1/clipboard",
            "/machines/m1/type-secret",
        ] {
            assert_eq!(
                classify_post_rate_limit(p),
                Some((PostRateLimitBucket::GuestInput, Some("m1"))),
                "{p}"
            );
        }
        assert_eq!(classify_post_rate_limit("/machines/m1/screenshot"), None);
        assert_eq!(classify_post_rate_limit("/machines/m1/start"), None);

        // Verify distinct capacities in RateLimiters::default() (40 create / 120 exec / 300 input)
        // and per-(actor, machine) key isolation for multi-agent workloads.
        let rl = crate::ratelimit::RateLimiters::default();
        for _ in 0..40 {
            assert!(rl.machine_create.check("actor-a").is_ok());
        }
        assert!(rl.machine_create.check("actor-a").is_err());
        let exec_m1 = post_rate_limit_key("actor-a", Some("m1"));
        let exec_m2 = post_rate_limit_key("actor-a", Some("m2"));
        for _ in 0..120 {
            assert!(rl.guest_exec.check(&exec_m1).is_ok());
        }
        assert!(rl.guest_exec.check(&exec_m1).is_err());
        assert!(
            rl.guest_exec.check(&exec_m2).is_ok(),
            "guest_exec must be isolated per machine so parallel agents don't starve each other"
        );
        // High-frequency guest_input bucket is independent and permits 300 burst per machine.
        let input_m1 = post_rate_limit_key("actor-a", Some("m1"));
        for _ in 0..300 {
            assert!(rl.guest_input.check(&input_m1).is_ok());
        }
        assert!(rl.guest_input.check(&input_m1).is_err());
    }

    #[tokio::test]
    async fn cloudflare_jwks_records_cooldown_on_error_and_enforces_no_redirect_and_size_cap() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let app = axum::Router::new()
            .route(
                "/err",
                axum::routing::get(move || {
                    let hits = hits_clone.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        StatusCode::INTERNAL_SERVER_ERROR
                    }
                }),
            )
            .route(
                "/redirect",
                axum::routing::get(|| async {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, "https://evil.example.com/jwks")],
                    )
                }),
            )
            .route(
                "/huge",
                axum::routing::get(|| async { "x".repeat(600 * 1024) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base_cfg = || CloudflareAccessConfig {
            team_domain: "example.cloudflareaccess.com".into(),
            aud: vec!["aud-1".into()],
            allowed_emails: vec!["alice@example.com".into()],
        };

        // 1. HTTP 500 records last_refresh_attempt so immediate retries obey cooldown.
        let cf_err = CloudflareAccessAuth::with_jwks_url(base_cfg(), format!("http://{addr}/err"));
        assert!(cf_err.get_key("k1").await.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(
            crate::read_unpoison(&cf_err.jwks)
                .last_refresh_attempt
                .is_some(),
            "failed JWKS refresh must record last_refresh_attempt"
        );
        // Second call within cooldown must NOT hit the server again.
        assert!(cf_err.get_key("k1").await.unwrap().is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 2. Redirect response is refused (Policy::none()).
        let cf_redir =
            CloudflareAccessAuth::with_jwks_url(base_cfg(), format!("http://{addr}/redirect"));
        assert!(cf_redir.get_key("k1").await.is_err());

        // 3. Oversized JWKS payload (> 512 KiB) is rejected.
        let cf_huge =
            CloudflareAccessAuth::with_jwks_url(base_cfg(), format!("http://{addr}/huge"));
        let err = cf_huge.get_key("k1").await.unwrap_err().to_string();
        assert!(err.contains("too large"), "{err}");

        srv.abort();
    }

    #[tokio::test]
    async fn lockout_blocks_dummy_cookie_bypass_and_allows_valid_cf_access_jwt() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::body::Body;
        use tower::ServiceExt as _;

        struct CountingCfResolver {
            calls: Arc<AtomicUsize>,
            cf: CloudflareAccessAuth,
        }

        #[async_trait]
        impl IdentityResolver for CountingCfResolver {
            async fn identify(
                &self,
                _: Option<SocketAddr>,
                headers: &HeaderMap,
            ) -> LabResult<Option<ResolvedAuth>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Some(jwt) = headers
                    .get(CF_ACCESS_JWT_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return self.cf.verify_jwt(jwt).await;
                }
                Ok(None)
            }
        }

        let (kp, jwk) = test_rsa_keypair();
        let cf_cfg = CloudflareAccessConfig {
            team_domain: "your-team.cloudflareaccess.com".into(),
            aud: vec!["aud-web-123".into()],
            allowed_emails: vec!["isaac@example.com".into()],
        };
        let mut keys = HashMap::new();
        keys.insert("k1".to_owned(), jwk);
        let cf = CloudflareAccessAuth::with_static_keys(cf_cfg.clone(), keys);

        let tdb = db::TestDb::create().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut cfg = crate::config::Config {
            data_dir: tmp.path().to_path_buf(),
            ..crate::config::Config::default()
        };
        cfg.auth.cloudflare_access = Some(cf_cfg);
        let st = AppState::try_new(crate::state::Deps {
            config: cfg,
            db: tdb.pool.clone(),
            nodes: Arc::new(crate::providers::NodeRegistry::new()),
            auth: Arc::new(CountingCfResolver {
                calls: calls.clone(),
                cf,
            }),
            probe: Arc::new(crate::capacity::FixedProbe::new(
                crate::test_support::roomy_host(),
            )),
            images: Arc::new(crate::images::FakeImages),
            secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
        })
        .unwrap();

        // Exhaust `auth_failures` for the resolved fallback IP so IP lockout is active.
        let ip_key = resolve_client_ip(None, &HeaderMap::new(), &[], true);
        while st.ratelimit.auth_failures.check(&ip_key).is_ok() {}
        assert!(st.ratelimit.auth_failures.is_limited(&ip_key).is_some());

        let app = crate::app(st.clone());

        // 1. Dummy `__Host-lab_session=x` MUST return 429 BEFORE invoking `identify`.
        let dummy_resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/me")
                    .header(header::COOKIE, "__Host-lab_session=x")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dummy_resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "dummy session cookie must not bypass early 429 lockout"
        );

        // 2. Valid CF Access user behind the same locked-out NAT IP MUST succeed (200 OK).
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let valid_jwt = sign_jwt(
            &kp,
            &serde_json::json!({ "alg": "RS256", "kid": "k1" }),
            &serde_json::json!({
                "iss": "https://your-team.cloudflareaccess.com",
                "aud": ["aud-web-123"],
                "exp": now + 300,
                "iat": now - 10,
                "type": "app",
                "sub": "user-sub-1",
                "email": "isaac@example.com",
            }),
        );
        let cf_resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/me")
                    .header(CF_ACCESS_JWT_HEADER, valid_jwt)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            cf_resp.status(),
            StatusCode::OK,
            "valid CF Access user behind locked-out NAT IP should not be blocked"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn watch_auth_revoked_fires_for_cf_access_disable_and_api_token_revoke() {
        use std::sync::Arc;

        let tdb = db::TestDb::create().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let st = AppState::try_new(crate::state::Deps {
            config: crate::config::Config {
                data_dir: tmp.path().to_path_buf(),
                ..crate::config::Config::default()
            },
            db: tdb.pool.clone(),
            nodes: Arc::new(crate::providers::NodeRegistry::new()),
            auth: Arc::new(crate::test_support::HeaderIdentity),
            probe: Arc::new(crate::capacity::FixedProbe::new(
                crate::test_support::roomy_host(),
            )),
            images: Arc::new(crate::images::FakeImages),
            secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
        })
        .unwrap();

        let (user, _) = db::upsert_user(&tdb, "cf@example.com", "CF User")
            .await
            .unwrap();

        // 1. CF Access user disablement triggers `watch_auth_revoked`.
        let cf_user = CurrentUser::new(user.clone(), AuthMethod::CloudflareAccess);
        let cf_watch = watch_auth_revoked(&st, &cf_user);
        st.session_revocations.revoke_user(user.id);
        tokio::time::timeout(Duration::from_secs(1), cf_watch)
            .await
            .expect("disabling CF Access user must trigger watch_auth_revoked");

        // 2. API token revocation triggers `watch_auth_revoked`.
        let (tok, _secret) =
            db::create_token(&tdb, user.id, "sse-tok", &[TokenScope::Read], None, None)
                .await
                .unwrap();
        let tok_user = CurrentUser::new(
            user.clone(),
            AuthMethod::ApiToken(TokenClaims {
                id: tok.id,
                name: tok.name.clone(),
                token_prefix: tok.token_prefix.clone(),
                scopes: tok.scopes.clone(),
                machine_prefix: None,
                allowed_secret_refs: None,
            }),
        );
        let tok_watch = watch_auth_revoked(&st, &tok_user);
        assert!(db::revoke_token(&tdb, tok.id).await.unwrap());
        tokio::time::timeout(Duration::from_secs(1), tok_watch)
            .await
            .expect("revoking API token must trigger watch_auth_revoked");
    }
}
