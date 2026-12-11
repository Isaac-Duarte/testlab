//! Built-in invite-only `local` human authentication:
//! - Argon2id password hashing (`argon2 0.6`, executed on `spawn_blocking`)
//! - Custom RFC 6238 TOTP 2FA on `aws-lc-rs::hmac`, `subtle`, `data-encoding` (`BASE32_NOPAD`),
//!   and `percent-encoding`, sealed via [`SecretBox`] (`AAD = "user_totp:<user_id>"`), with atomic
//!   replay protection (`users.totp_last_step`) and single-use hashed recovery codes
//! - Separate short-lived pre-2FA challenge tokens (never stored in `user_sessions` and never
//!   accepted by `require_user`)
//! - First-boot one-time admin bootstrap token (delivered via `#token=...` URL fragment)
//! - RFC 6265 session cookies (`cookie 0.18`): `__Host-lab_session` (`HttpOnly`, `Secure`,
//!   `Path=/`, `SameSite=Lax`) on HTTPS origins, with explicit `allow_insecure_lan_cookie = true`
//!   opt-in (`lab_session`) for plain-HTTP LAN installs
//! - Active revocation teardown via [`SessionRevocationHub`] for open `/api/events` SSE streams
//!   and `/api/console/ws` tunnels

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher as _, PasswordVerifier as _};
use aws_lc_rs::hmac;
use axum::http::{HeaderMap, HeaderValue, header};
use chacha20poly1305::Key;
use chacha20poly1305::aead::Generate;
use cookie::{Cookie, SameSite};
use data_encoding::BASE32_NOPAD;
use lab_core::{LabError, LabResult};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

/// RFC 3986 unreserved-safe percent-encoding set for `otpauth://` URI labels and query params.
const OTPAUTH_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
use subtle::ConstantTimeEq as _;
use time::OffsetDateTime;
use tokio::sync::broadcast;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::auth::{AuthMethod, Identity, ResolvedAuth};
use crate::db::{self, Db};
use crate::secrets::SecretBox;

/// HTTPS-only session cookie name (enforces `Secure`, `Path=/`, no `Domain` per RFC 6265bis).
pub const SECURE_SESSION_COOKIE_NAME: &str = "__Host-lab_session";
/// Opt-in plain-HTTP LAN session cookie name (only honored when `allow_insecure_lan_cookie = true`).
pub const INSECURE_LAN_SESSION_COOKIE_NAME: &str = "lab_session";

/// Minimum password length for local accounts.
pub const MIN_PASSWORD_LEN: usize = 12;
/// Maximum password length accepted (bounds Argon2id input processing).
pub const MAX_PASSWORD_LEN: usize = 256;
/// TOTP time step in seconds (RFC 6238 standard).
pub const TOTP_PERIOD_SECS: i64 = 30;
/// Number of single-use recovery codes generated on TOTP enrollment.
pub const RECOVERY_CODE_COUNT: usize = 10;

/// Lifetime of a pre-2FA login challenge token (seconds).
const PRE_AUTH_TTL: Duration = Duration::from_secs(300);
/// Lifetime of a pending (unconfirmed) TOTP enrollment secret (seconds).
const PENDING_TOTP_TTL: Duration = Duration::from_secs(600);
/// Lifetime of the startup one-time bootstrap token (1 hour).
const BOOTSTRAP_TTL: Duration = Duration::from_secs(3600);
/// Upper bound on tracked in-memory pre-2FA / pending TOTP entries.
const MAX_EPHEMERAL_ENTRIES: usize = 4096;

/// `SecretBox` AAD purpose string for sealing a user's TOTP secret.
#[must_use]
pub fn totp_secret_purpose(user_id: Uuid) -> String {
    format!("user_totp:{user_id}")
}

/// Active session cookie name based on `allow_insecure_lan_cookie`.
#[must_use]
pub const fn session_cookie_name(allow_insecure_lan_cookie: bool) -> &'static str {
    if allow_insecure_lan_cookie {
        INSECURE_LAN_SESSION_COOKIE_NAME
    } else {
        SECURE_SESSION_COOKIE_NAME
    }
}

/// Validate a plaintext password against length bounds.
pub fn validate_password(password: &str) -> LabResult<()> {
    let chars = password.chars().count();
    if chars < MIN_PASSWORD_LEN {
        return Err(LabError::invalid(
            format!("Password must be at least {MIN_PASSWORD_LEN} characters"),
            Some("Choose a longer passphrase (12 or more characters)."),
        ));
    }
    if password.len() > MAX_PASSWORD_LEN {
        return Err(LabError::invalid(
            format!("Password must be at most {MAX_PASSWORD_LEN} bytes"),
            None,
        ));
    }
    Ok(())
}

/// Validate and normalize an email / login address.
pub fn normalize_email(raw: &str) -> LabResult<String> {
    let email = raw.trim().to_lowercase();
    if email.len() < 3
        || email.len() > 254
        || !email.contains('@')
        || email.starts_with('@')
        || email.ends_with('@')
        || email.chars().any(char::is_whitespace)
    {
        return Err(LabError::invalid(
            "Enter a valid email address",
            Some("For example: alice@example.com."),
        ));
    }
    Ok(email)
}

/// Hash a password using Argon2id (default OWASP parameters) on a blocking worker thread.
pub async fn hash_password(password: String) -> LabResult<String> {
    validate_password(&password)?;
    let password = Zeroizing::new(password);
    tokio::task::spawn_blocking(move || {
        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|h| h.to_string())
            .map_err(|e| LabError::Other(format!("argon2id hash failed: {e}").into()))
    })
    .await
    .map_err(|e| LabError::Other(format!("argon2id task join failed: {e}").into()))?
}

/// Verify a password against an Argon2id PHC string on a blocking worker thread.
pub async fn verify_password(password: String, phc_hash: String) -> LabResult<bool> {
    if password.len() > MAX_PASSWORD_LEN {
        return Ok(false);
    }
    let password = Zeroizing::new(password);
    tokio::task::spawn_blocking(move || {
        let Ok(parsed) = PasswordHash::new(&phc_hash) else {
            return false;
        };
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
    .await
    .map_err(|e| LabError::Other(format!("argon2id verify join failed: {e}").into()))
}

// ---------- RFC 6238 TOTP (~35 LOC on aws-lc-rs::hmac + subtle + data-encoding) ----------

/// Generate a fresh 160-bit (20-byte) CSPRNG TOTP secret encoded as unpadded RFC 4648 Base32.
#[must_use]
pub fn generate_totp_secret_base32() -> String {
    let bytes = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
    BASE32_NOPAD.encode(&bytes[..20])
}

/// Build an `otpauth://totp/...` URI for client-side QR code rendering.
#[must_use]
pub fn build_otpauth_uri(issuer: &str, account_email: &str, secret_base32: &str) -> String {
    let issuer_clean = if issuer.trim().is_empty() {
        "Testlab"
    } else {
        issuer.trim()
    };
    let enc_issuer = utf8_percent_encode(issuer_clean, OTPAUTH_ENCODE_SET).to_string();
    let enc_email = utf8_percent_encode(account_email.trim(), OTPAUTH_ENCODE_SET).to_string();
    format!(
        "otpauth://totp/{enc_issuer}:{enc_email}?secret={secret_base32}&issuer={enc_issuer}&algorithm=SHA1&digits=6&period={TOTP_PERIOD_SECS}"
    )
}

/// Compute the 6-digit RFC 6238 TOTP code for `secret_bytes` at discrete 30-second `step`.
#[must_use]
pub fn totp_code_for_step(secret_bytes: &[u8], step: i64) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret_bytes);
    let msg = (step as u64).to_be_bytes();
    let tag = hmac::sign(&key, &msg);
    let mac = tag.as_ref();
    let offset = usize::from(mac[19] & 0x0f);
    let bin = (u32::from(mac[offset] & 0x7f) << 24)
        | (u32::from(mac[offset + 1]) << 16)
        | (u32::from(mac[offset + 2]) << 8)
        | u32::from(mac[offset + 3]);
    format!("{:06}", bin % 1_000_000)
}

/// Verify a user-supplied 6-digit TOTP code against `secret_base32` at `unix_secs` (±1 step skew).
///
/// Returns `Some(matched_step)` in constant time if valid so the caller can enforce replay
/// protection via `users.totp_last_step`.
#[must_use]
pub fn verify_totp_code(secret_base32: &str, code: &str, unix_secs: i64) -> Option<i64> {
    let clean: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if clean.len() != 6 || !clean.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secret_bytes = BASE32_NOPAD.decode(secret_base32.as_bytes()).ok()?;
    let current_step = unix_secs.div_euclid(TOTP_PERIOD_SECS);
    let mut matched = None;
    for delta in [-1i64, 0, 1] {
        let step = current_step + delta;
        let expected = totp_code_for_step(&secret_bytes, step);
        if bool::from(expected.as_bytes().ct_eq(clean.as_bytes())) {
            matched = Some(step);
        }
    }
    matched
}

/// Generate [`RECOVERY_CODE_COUNT`] high-entropy recovery codes and their SHA-256 hashes.
///
/// Each code has 60 bits of entropy formatted as `XXXX-XXXX-XXXX` (base32 alphabet, case-insensitive).
#[must_use]
pub fn generate_recovery_codes() -> (Vec<String>, Vec<String>) {
    let mut plaintext = Vec::with_capacity(RECOVERY_CODE_COUNT);
    let mut hashes = Vec::with_capacity(RECOVERY_CODE_COUNT);
    for _ in 0..RECOVERY_CODE_COUNT {
        let raw = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
        // 8 bytes = 64 bits -> 13 base32 chars; take 12 chars = 60 bits.
        let b32 = BASE32_NOPAD.encode(&raw[..8]);
        let code = format!("{}-{}-{}", &b32[0..4], &b32[4..8], &b32[8..12]);
        hashes.push(hash_recovery_code(&code));
        plaintext.push(code);
    }
    (plaintext, hashes)
}

/// Normalize and SHA-256 hash a recovery code for storage or verification.
#[must_use]
pub fn hash_recovery_code(code: &str) -> String {
    let normalized: String = code
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    db::hash_token(&format!("totp_recovery:{normalized}"))
}

// ---------- Session cookies (`cookie 0.18`, no signed/private) ----------

/// Build a `Set-Cookie` header value storing `raw_token`.
///
/// On HTTPS origins (`allow_insecure_lan_cookie == false`), emits `__Host-lab_session` with
/// `HttpOnly`, `Secure`, `Path=/`, `SameSite=Lax`. When `allow_insecure_lan_cookie == true`,
/// emits `lab_session` with `HttpOnly`, `Path=/`, `SameSite=Lax` (no `Secure`, no `__Host-`).
pub fn build_session_set_cookie(
    raw_token: &str,
    max_age_secs: i64,
    allow_insecure_lan_cookie: bool,
) -> LabResult<HeaderValue> {
    let name = session_cookie_name(allow_insecure_lan_cookie);
    let mut builder = Cookie::build((name, raw_token))
        .http_only(true)
        .path("/")
        .same_site(SameSite::Lax)
        .max_age(cookie::time::Duration::seconds(max_age_secs.max(0)));
    if !allow_insecure_lan_cookie {
        builder = builder.secure(true);
    }
    let cookie = builder.build();
    HeaderValue::from_str(&cookie.to_string())
        .map_err(|e| LabError::Other(format!("invalid session cookie header: {e}").into()))
}

/// Build a `Set-Cookie` header value that immediately expires the session cookie.
pub fn build_clear_session_cookie(allow_insecure_lan_cookie: bool) -> LabResult<HeaderValue> {
    build_session_set_cookie("", 0, allow_insecure_lan_cookie)
}

/// Extract the raw session cookie value from HTTP `Cookie` headers using `cookie 0.18`.
#[must_use]
pub fn extract_session_cookie(
    headers: &HeaderMap,
    allow_insecure_lan_cookie: bool,
) -> Option<String> {
    let target = session_cookie_name(allow_insecure_lan_cookie);
    for raw_hdr in headers.get_all(header::COOKIE) {
        let Ok(hdr_str) = raw_hdr.to_str() else {
            continue;
        };
        for parsed in Cookie::split_parse(hdr_str).flatten() {
            if parsed.name() == target {
                let val = parsed.value().trim();
                if !val.is_empty() {
                    return Some(val.to_owned());
                }
            }
        }
    }
    None
}

/// Returns `true` if the request carries any `labd` session cookie (secure or insecure LAN).
#[must_use]
pub fn has_session_cookie(headers: &HeaderMap, allow_insecure_lan_cookie: bool) -> bool {
    extract_session_cookie(headers, allow_insecure_lan_cookie).is_some()
}

// ---------- Local session verifier ----------

/// Verifies `user_sessions` cookie tokens against PostgreSQL and rejects disabled users.
pub struct LocalSessionAuth {
    db: Db,
    allow_insecure_lan_cookie: bool,
}

impl LocalSessionAuth {
    #[must_use]
    pub const fn new(db: Db, allow_insecure_lan_cookie: bool) -> Self {
        Self {
            db,
            allow_insecure_lan_cookie,
        }
    }

    /// Authenticate a request's session cookie (if present and valid).
    pub async fn verify_headers(&self, headers: &HeaderMap) -> LabResult<Option<ResolvedAuth>> {
        let Some(raw) = extract_session_cookie(headers, self.allow_insecure_lan_cookie) else {
            return Ok(None);
        };
        self.verify_token(&raw).await
    }

    /// Authenticate a raw opaque session token string.
    pub async fn verify_token(&self, raw_token: &str) -> LabResult<Option<ResolvedAuth>> {
        let token = raw_token.trim();
        if token.is_empty() {
            return Ok(None);
        }
        let hash = db::hash_token(token);
        let Some((session, stored_hash)) = db::find_session_by_hash(&self.db, &hash).await? else {
            return Ok(None);
        };
        if !bool::from(hash.as_bytes().ct_eq(stored_hash.as_bytes())) {
            return Ok(None);
        }
        if session.revoked_at.is_some() || OffsetDateTime::now_utc() >= session.expires_at {
            return Ok(None);
        }
        let Some(record) = db::get_user_auth_record(&self.db, session.user_id).await? else {
            return Ok(None);
        };
        if record.disabled_at.is_some() {
            return Ok(None);
        }
        if let Err(e) = db::touch_session_last_seen(&self.db, session.id).await {
            tracing::warn!(error = %e, session_id = %session.id, "failed to update session last_seen_at");
        }
        Ok(Some(ResolvedAuth {
            identity: Identity {
                login: record.user.login,
                display_name: record.user.display_name,
            },
            method: AuthMethod::LocalSession {
                session_id: session.id,
            },
        }))
    }
}

// ---------- Active session revocation hub (tears down SSE & console WS) ----------

/// Event broadcast when one or more human sessions are revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRevocation {
    /// One specific session was revoked (logout, `DELETE /api/auth/sessions/{id}`).
    Session(Uuid),
    /// All sessions for `user_id` were revoked (disable, role demotion, admin/CLI reset).
    User(Uuid),
    /// All sessions for `user_id` EXCEPT `keep_session_id` were revoked (password/TOTP change).
    UserExcept {
        user_id: Uuid,
        keep_session_id: Option<Uuid>,
    },
}

impl SessionRevocation {
    #[must_use]
    pub fn matches(self, user_id: Uuid, session_id: Uuid) -> bool {
        match self {
            Self::Session(sid) => sid == session_id,
            Self::User(uid) => uid == user_id,
            Self::UserExcept {
                user_id: uid,
                keep_session_id,
            } => {
                uid == user_id
                    && match keep_session_id {
                        Some(keep) => keep != session_id,
                        None => true,
                    }
            }
        }
    }
}

/// Lightweight broadcast registry notifying live `/api/events` SSE streams and `/api/console/ws`
/// tunnels the instant their backing session (or user) is revoked.
#[derive(Debug, Clone)]
pub struct SessionRevocationHub {
    tx: broadcast::Sender<SessionRevocation>,
}

impl Default for SessionRevocationHub {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self { tx }
    }
}

impl SessionRevocationHub {
    /// Notify subscribers that a single session was revoked.
    pub fn revoke_session(&self, session_id: Uuid) {
        let _ = self.tx.send(SessionRevocation::Session(session_id));
    }

    /// Notify subscribers that every session belonging to `user_id` was revoked.
    pub fn revoke_user(&self, user_id: Uuid) {
        let _ = self.tx.send(SessionRevocation::User(user_id));
    }

    /// Notify subscribers that all sessions for `user_id` except `keep_session_id` were revoked.
    pub fn revoke_other_sessions(&self, user_id: Uuid, keep_session_id: Option<Uuid>) {
        let _ = self.tx.send(SessionRevocation::UserExcept {
            user_id,
            keep_session_id,
        });
    }

    /// Subscribe to revocation notifications.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<SessionRevocation> {
        self.tx.subscribe()
    }

    /// Subscribe eagerly and return a future that resolves as soon as `(user_id, session_id)` is
    /// revoked (or immediately on broadcast lag, fail-closed).
    ///
    /// Calling `subscribe()` synchronously eliminates any race window between handler setup and
    /// the first poll of the SSE stream or WebSocket tunnel.
    pub fn watch_revoked(
        &self,
        user_id: Uuid,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut rx = self.subscribe();
        async move {
            loop {
                match rx.recv().await {
                    Ok(ev) if ev.matches(user_id, session_id) => return,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => return,
                    Err(broadcast::error::RecvError::Closed) => {
                        std::future::pending::<()>().await;
                    }
                }
            }
        }
    }
}

// ---------- Ephemeral in-memory state: bootstrap token, pre-2FA challenges, pending TOTP ----------

#[derive(Debug)]
struct BootstrapSlot {
    token_hash: String,
    expires_at: Instant,
    used: bool,
}

#[derive(Debug)]
struct PreAuthChallenge {
    user_id: Uuid,
    expires_at: Instant,
}

#[derive(Debug)]
struct PendingTotp {
    secret_base32: Zeroizing<String>,
    expires_at: Instant,
}

/// In-memory coordinator for local-auth ephemeral secrets (bootstrap token, pre-2FA challenges,
/// and pending TOTP enrollments).
#[derive(Debug, Default)]
pub struct LocalAuthState {
    bootstrap: Mutex<Option<BootstrapSlot>>,
    pre_auth: Mutex<HashMap<String, PreAuthChallenge>>,
    pending_totp: Mutex<HashMap<Uuid, PendingTotp>>,
}

impl LocalAuthState {
    /// Mint a fresh 256-bit single-use startup bootstrap token (when `users` is empty) and return
    /// the raw token so `main` (or tests) can present it as a `#token=...` URL fragment.
    #[must_use]
    pub fn issue_bootstrap_token(&self) -> String {
        let (raw, hash) = db::generate_random_secret_and_hash();
        let mut slot = crate::lock_unpoison(&self.bootstrap);
        *slot = Some(BootstrapSlot {
            token_hash: hash,
            expires_at: Instant::now() + BOOTSTRAP_TTL,
            used: false,
        });
        raw
    }

    /// Build the fragment-only bootstrap URL (`<origin>/bootstrap#token=<raw>`).
    ///
    /// Uses `#token=...` fragment (never a URL path segment or query string) so `TraceLayer` and
    /// reverse proxy access logs never record the secret.
    #[must_use]
    pub fn format_bootstrap_url(
        public_origin: Option<&str>,
        listen: &str,
        raw_token: &str,
    ) -> String {
        let base = public_origin.map_or_else(
            || format!("http://{listen}"),
            |o| o.trim_end_matches('/').to_owned(),
        );
        format!("{base}/bootstrap#token={raw_token}")
    }

    /// Atomically verify and consume the single-use bootstrap token in constant time.
    pub fn consume_bootstrap_token(&self, raw_token: &str) -> bool {
        let presented_hash = db::hash_token(raw_token.trim());
        let mut slot = crate::lock_unpoison(&self.bootstrap);
        let Some(state) = slot.as_mut() else {
            return false;
        };
        if state.used || Instant::now() >= state.expires_at {
            return false;
        }
        if !bool::from(presented_hash.as_bytes().ct_eq(state.token_hash.as_bytes())) {
            return false;
        }
        state.used = true;
        true
    }

    /// Issue a short-lived pre-2FA challenge token bound to `user_id`.
    ///
    /// Stored strictly in memory (never in `user_sessions`) so it can NEVER satisfy `require_user`.
    #[must_use]
    pub fn issue_pre_auth_challenge(&self, user_id: Uuid) -> String {
        let (raw, hash) = db::generate_random_secret_and_hash();
        let now = Instant::now();
        let mut map = crate::lock_unpoison(&self.pre_auth);
        map.retain(|_, c| c.expires_at > now);
        if map.len() >= MAX_EPHEMERAL_ENTRIES
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, c)| c.expires_at)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(
            hash,
            PreAuthChallenge {
                user_id,
                expires_at: now + PRE_AUTH_TTL,
            },
        );
        raw
    }

    /// Peek the `user_id` associated with an unexpired pre-2FA challenge without consuming it
    /// (so an invalid TOTP code can be retried until rate-limited/locked out).
    #[must_use]
    pub fn lookup_pre_auth_challenge(&self, raw_token: &str) -> Option<Uuid> {
        let hash = db::hash_token(raw_token.trim());
        let now = Instant::now();
        let mut map = crate::lock_unpoison(&self.pre_auth);
        let entry = map.get(&hash)?;
        if now >= entry.expires_at {
            map.remove(&hash);
            return None;
        }
        Some(entry.user_id)
    }

    /// Consume (delete) a pre-2FA challenge token after successful verification or lockout.
    pub fn consume_pre_auth_challenge(&self, raw_token: &str) -> Option<Uuid> {
        let hash = db::hash_token(raw_token.trim());
        let now = Instant::now();
        let mut map = crate::lock_unpoison(&self.pre_auth);
        let entry = map.remove(&hash)?;
        (now < entry.expires_at).then_some(entry.user_id)
    }

    /// Store a pending (unconfirmed) TOTP secret for `user_id`.
    pub fn set_pending_totp(&self, user_id: Uuid, secret_base32: String) {
        let now = Instant::now();
        let mut map = crate::lock_unpoison(&self.pending_totp);
        map.retain(|_, p| p.expires_at > now);
        map.insert(
            user_id,
            PendingTotp {
                secret_base32: Zeroizing::new(secret_base32),
                expires_at: now + PENDING_TOTP_TTL,
            },
        );
    }

    /// Read a pending (unconfirmed) TOTP secret for `user_id` without removing it yet.
    #[must_use]
    pub fn get_pending_totp(&self, user_id: Uuid) -> Option<Zeroizing<String>> {
        let now = Instant::now();
        let mut map = crate::lock_unpoison(&self.pending_totp);
        let entry = map.get(&user_id)?;
        if now >= entry.expires_at {
            map.remove(&user_id);
            return None;
        }
        Some(entry.secret_base32.clone())
    }

    /// Remove a pending TOTP enrollment secret once confirmed or aborted.
    pub fn clear_pending_totp(&self, user_id: Uuid) {
        crate::lock_unpoison(&self.pending_totp).remove(&user_id);
    }
}

/// Seal a user's Base32 TOTP secret with `SecretBox` (`AAD = "user_totp:<user_id>"`).
pub fn seal_totp_secret(
    secrets: &SecretBox,
    user_id: Uuid,
    secret_base32: &str,
) -> LabResult<String> {
    secrets.seal(&totp_secret_purpose(user_id), secret_base32)
}

/// Open a user's sealed Base32 TOTP secret with `SecretBox` (`AAD = "user_totp:<user_id>"`).
pub fn open_totp_secret(
    secrets: &SecretBox,
    user_id: Uuid,
    sealed: &str,
) -> LabResult<Zeroizing<String>> {
    secrets
        .open(&totp_secret_purpose(user_id), sealed)
        .map(Zeroizing::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_sha1_test_vector() {
        // RFC 6238 Appendix B test vector for SHA-1:
        // Secret = ASCII "12345678901234567890" (20 bytes)
        // T = 59s (step 1) -> 8-digit 94287082 -> 6-digit 287082
        // T = 1111111109s (step 37037036) -> 8-digit 07081804 -> 6-digit 081804
        let secret = b"12345678901234567890";
        assert_eq!(totp_code_for_step(secret, 59 / 30), "287082");
        assert_eq!(totp_code_for_step(secret, 1_111_111_109 / 30), "081804");

        let b32 = BASE32_NOPAD.encode(secret);
        assert_eq!(verify_totp_code(&b32, "287082", 59), Some(1));
        // ±1 step skew accepted
        assert_eq!(verify_totp_code(&b32, "287082", 89), Some(1));
        // Outside ±1 step rejected
        assert_eq!(verify_totp_code(&b32, "287082", 120), None);
    }

    #[test]
    fn otpauth_uri_escapes_issuer_and_email() {
        let uri = build_otpauth_uri("Testlab Corp", "alice+dev@example.com", "JBSWY3DPEHPK3PXP");
        assert!(uri.starts_with("otpauth://totp/Testlab%20Corp:alice%2Bdev%40example.com?"));
        assert!(uri.contains("secret=JBSWY3DPEHPK3PXP"));
        assert!(uri.contains("issuer=Testlab%20Corp"));
        assert!(uri.contains("digits=6&period=30"));
    }

    #[test]
    fn session_cookie_secure_vs_insecure_lan_opt_in() {
        let secure_hdr = build_session_set_cookie("tok123", 3600, false).unwrap();
        let s = secure_hdr.to_str().unwrap();
        assert!(s.starts_with("__Host-lab_session=tok123"), "{s}");
        assert!(s.contains("HttpOnly"), "{s}");
        assert!(s.contains("Secure"), "{s}");
        assert!(s.contains("SameSite=Lax"), "{s}");
        assert!(s.contains("Path=/"), "{s}");

        let lan_hdr = build_session_set_cookie("tok123", 3600, true).unwrap();
        let l = lan_hdr.to_str().unwrap();
        assert!(l.starts_with("lab_session=tok123"), "{l}");
        assert!(!l.contains("Secure"), "{l}");
        assert!(!l.contains("__Host-"), "{l}");

        let mut hm = HeaderMap::new();
        hm.insert(
            header::COOKIE,
            HeaderValue::from_static("__Host-lab_session=abc; other=1"),
        );
        assert_eq!(extract_session_cookie(&hm, false).as_deref(), Some("abc"));
        // Strict: secure cookie name is not confused with insecure LAN name.
        assert_eq!(extract_session_cookie(&hm, true), None);
    }

    #[test]
    fn bootstrap_url_uses_fragment_never_path_or_query() {
        let url = LocalAuthState::format_bootstrap_url(
            Some("https://testlab.example.com"),
            "127.0.0.1:7610",
            "secret_tok_abc",
        );
        assert_eq!(
            url,
            "https://testlab.example.com/bootstrap#token=secret_tok_abc"
        );
        assert!(!url.contains("?token="));
    }
}
