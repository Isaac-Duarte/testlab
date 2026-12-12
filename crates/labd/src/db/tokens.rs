//! API token persistence (`api_tokens` table) and CSPRNG token generation/hashing.

use std::sync::OnceLock;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::Key;
use chacha20poly1305::aead::Generate;
use lab_core::{ApiToken, LabResult, TokenScope};
use sha2::{Digest, Sha256};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use tokio::sync::broadcast;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{Db, DbExt, now};

static TOKEN_REVOCATIONS: OnceLock<broadcast::Sender<Uuid>> = OnceLock::new();

fn token_revocation_tx() -> &'static broadcast::Sender<Uuid> {
    TOKEN_REVOCATIONS.get_or_init(|| {
        let (tx, _) = broadcast::channel(256);
        tx
    })
}

/// Subscribe to API token revocation notifications (used to terminate live SSE streams
/// authenticated with a revoked Bearer token).
#[must_use]
pub fn subscribe_token_revocations() -> broadcast::Receiver<Uuid> {
    token_revocation_tx().subscribe()
}

/// Broadcast that API token `id` was revoked.
pub fn notify_token_revoked(id: Uuid) {
    let _ = token_revocation_tx().send(id);
}

/// Default lifetime (days) when `expires_in_days` is omitted on token creation.
pub const DEFAULT_TOKEN_EXPIRES_DAYS: u32 = 90;
/// Maximum allowed token lifetime in days.
pub const MAX_TOKEN_EXPIRES_DAYS: u32 = 365;

/// Generate a fresh 256-bit API token secret:
/// returns `(token_prefix, plaintext_secret, sha256_hex_hash)`.
///
/// Format: `lab_<8-hex-prefix>_<32-byte-csprng-base64url>`.
pub fn generate_token_secret() -> (String, String, String) {
    let prefix_bytes = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
    let secret_bytes = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
    let prefix = format!("lab_{}", hex::encode(&prefix_bytes[..4]));
    let body = URL_SAFE_NO_PAD.encode(*secret_bytes);
    let full = format!("{prefix}_{body}");
    let hash = hash_token(&full);
    (prefix, full, hash)
}

/// Compute the lowercase hex SHA-256 digest of a Bearer token secret.
pub fn hash_token(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

#[derive(FromRow)]
struct TokenRow {
    id: Uuid,
    user_id: Uuid,
    name: String,
    token_prefix: String,
    token_hash: String,
    scopes: Json<Vec<TokenScope>>,
    machine_prefix: Option<String>,
    allowed_secret_refs: Option<Vec<String>>,
    created_at: OffsetDateTime,
    expires_at: Option<OffsetDateTime>,
    last_used_at: Option<OffsetDateTime>,
    revoked_at: Option<OffsetDateTime>,
}

impl TokenRow {
    fn into_api_token(self) -> (ApiToken, String) {
        let token = ApiToken {
            id: self.id,
            user_id: self.user_id,
            name: self.name,
            token_prefix: self.token_prefix,
            scopes: self.scopes.0,
            machine_prefix: self.machine_prefix,
            allowed_secret_refs: self.allowed_secret_refs,
            created_at: self.created_at,
            expires_at: self.expires_at,
            last_used_at: self.last_used_at,
            revoked_at: self.revoked_at,
        };
        (token, self.token_hash)
    }
}

/// Insert a new API token and return `(metadata, one_time_plaintext_secret)`.
pub async fn create_token(
    db: &Db,
    user_id: Uuid,
    name: &str,
    scopes: &[TokenScope],
    machine_prefix: Option<&str>,
    expires_at: Option<OffsetDateTime>,
) -> LabResult<(ApiToken, String)> {
    create_token_with_secret_allowlist(db, user_id, name, scopes, machine_prefix, None, expires_at)
        .await
}

/// Insert a new API token with an optional `allowed_secret_refs` allowlist and return
/// `(metadata, one_time_plaintext_secret)`.
pub async fn create_token_with_secret_allowlist(
    db: &Db,
    user_id: Uuid,
    name: &str,
    scopes: &[TokenScope],
    machine_prefix: Option<&str>,
    allowed_secret_refs: Option<&[String]>,
    expires_at: Option<OffsetDateTime>,
) -> LabResult<(ApiToken, String)> {
    let id = Uuid::new_v4();
    let created = now();
    let (prefix, secret, hash) = generate_token_secret();

    sqlx::query(
        "INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, scopes,
                                 machine_prefix, allowed_secret_refs, created_at, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(id)
    .bind(user_id)
    .bind(name)
    .bind(&prefix)
    .bind(&hash)
    .bind(Json(scopes))
    .bind(machine_prefix)
    .bind(allowed_secret_refs)
    .bind(created)
    .bind(expires_at)
    .execute(db)
    .await
    .db()?;

    let token = ApiToken {
        id,
        user_id,
        name: name.to_owned(),
        token_prefix: prefix,
        scopes: scopes.to_vec(),
        machine_prefix: machine_prefix.map(str::to_owned),
        allowed_secret_refs: allowed_secret_refs.map(<[String]>::to_vec),
        created_at: created,
        expires_at,
        last_used_at: None,
        revoked_at: None,
    };
    Ok((token, secret))
}

/// List all API tokens belonging to `user_id` (newest first).
pub async fn list_tokens_for_user(db: &Db, user_id: Uuid) -> LabResult<Vec<ApiToken>> {
    let rows = sqlx::query_as::<_, TokenRow>(
        "SELECT * FROM api_tokens WHERE user_id = $1 ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(db)
    .await
    .db()?;
    Ok(rows.into_iter().map(|r| r.into_api_token().0).collect())
}

/// List every API token in the database together with its owner's login (for CLI admin tooling).
pub async fn list_all_tokens(db: &Db) -> LabResult<Vec<(ApiToken, String)>> {
    #[derive(FromRow)]
    struct RowWithLogin {
        id: Uuid,
        user_id: Uuid,
        name: String,
        token_prefix: String,
        token_hash: String,
        scopes: Json<Vec<TokenScope>>,
        machine_prefix: Option<String>,
        allowed_secret_refs: Option<Vec<String>>,
        created_at: OffsetDateTime,
        expires_at: Option<OffsetDateTime>,
        last_used_at: Option<OffsetDateTime>,
        revoked_at: Option<OffsetDateTime>,
        user_login: String,
    }

    let rows = sqlx::query_as::<_, RowWithLogin>(
        "SELECT t.*, u.login AS user_login
         FROM api_tokens t
         JOIN users u ON u.id = t.user_id
         ORDER BY t.created_at DESC",
    )
    .fetch_all(db)
    .await
    .db()?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let login = r.user_login;
            let row = TokenRow {
                id: r.id,
                user_id: r.user_id,
                name: r.name,
                token_prefix: r.token_prefix,
                token_hash: r.token_hash,
                scopes: r.scopes,
                machine_prefix: r.machine_prefix,
                allowed_secret_refs: r.allowed_secret_refs,
                created_at: r.created_at,
                expires_at: r.expires_at,
                last_used_at: r.last_used_at,
                revoked_at: r.revoked_at,
            };
            (row.into_api_token().0, login)
        })
        .collect())
}

/// Fetch one token by UUID.
pub async fn get_token(db: &Db, id: Uuid) -> LabResult<Option<ApiToken>> {
    let row = sqlx::query_as::<_, TokenRow>("SELECT * FROM api_tokens WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
        .db()?;
    Ok(row.map(|r| r.into_api_token().0))
}

/// Look up a token by its SHA-256 hex digest, returning `(metadata, stored_hash)` for
/// constant-time comparison by the caller.
pub async fn find_token_by_hash(db: &Db, hash: &str) -> LabResult<Option<(ApiToken, String)>> {
    let row = sqlx::query_as::<_, TokenRow>("SELECT * FROM api_tokens WHERE token_hash = $1")
        .bind(hash)
        .fetch_optional(db)
        .await
        .db()?;
    Ok(row.map(TokenRow::into_api_token))
}

/// Look up a token by full UUID or exact `token_prefix` (e.g. `lab_1a2b3c4d`).
pub async fn find_token_by_id_or_prefix(db: &Db, query: &str) -> LabResult<Option<ApiToken>> {
    let q = query.trim();
    if let Ok(id) = q.parse::<Uuid>() {
        return get_token(db, id).await;
    }
    let row = sqlx::query_as::<_, TokenRow>("SELECT * FROM api_tokens WHERE token_prefix = $1")
        .bind(q)
        .fetch_optional(db)
        .await
        .db()?;
    Ok(row.map(|r| r.into_api_token().0))
}

/// Minimum interval (seconds) between `last_used_at` updates for the same token.
pub const LAST_USED_DEBOUNCE_SECS: i64 = 60;

/// Record `last_used_at = now` for a token, debounced to at most once every 60 seconds so rapid
/// MCP call bursts do not issue redundant writes on every request.
///
/// Returns `true` when the row was updated and `false` when skipped within the debounce window.
pub async fn touch_token_last_used(db: &Db, id: Uuid) -> LabResult<bool> {
    let current = now();
    let cutoff = current - time::Duration::seconds(LAST_USED_DEBOUNCE_SECS);
    let res = sqlx::query(
        "UPDATE api_tokens SET last_used_at = $2
         WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < $3)",
    )
    .bind(id)
    .bind(current)
    .bind(cutoff)
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() > 0)
}

/// Revoke a token (`revoked_at = now`). Returns `true` if a non-revoked token was updated.
pub async fn revoke_token(db: &Db, id: Uuid) -> LabResult<bool> {
    let res =
        sqlx::query("UPDATE api_tokens SET revoked_at = $2 WHERE id = $1 AND revoked_at IS NULL")
            .bind(id)
            .bind(now())
            .execute(db)
            .await
            .db()?;
    let revoked = res.rows_affected() > 0;
    if revoked {
        notify_token_revoked(id);
    }
    Ok(revoked)
}
