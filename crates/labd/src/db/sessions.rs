//! PostgreSQL persistence for built-in local human auth:
//! - `user_sessions` (revocable cookie sessions, SHA-256 hashed)
//! - `user_invites` (single-use invite & password-reset tokens, SHA-256 hashed)
//! - `user_totp_recovery_codes` (single-use hashed TOTP backup codes)
//! - local auth columns on `users` (`password_hash`, `totp_secret_sealed`, `totp_last_step`, `disabled_at`)

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::Key;
use chacha20poly1305::aead::Generate;
use lab_core::{InvitePurpose, LabError, LabResult, Role, User, UserInvite};
use sqlx::FromRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::settings::default_quota;
use super::tokens::hash_token;
use super::{Db, DbExt, dec, enc, is_unique_violation, now};

/// Minimum interval (seconds) between `user_sessions.last_seen_at` DB writes.
pub const SESSION_LAST_SEEN_DEBOUNCE_SECS: i64 = 60;

/// Full local-auth credential and status columns for a `users` row.
#[derive(Debug, Clone)]
pub struct UserAuthRecord {
    pub user: User,
    pub password_hash: Option<String>,
    pub totp_secret_sealed: Option<String>,
    pub totp_last_step: Option<i64>,
    pub disabled_at: Option<OffsetDateTime>,
}

/// One row from `user_sessions`.
#[derive(Debug, Clone)]
pub struct UserSession {
    pub id: Uuid,
    pub user_id: Uuid,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub last_seen_at: OffsetDateTime,
    pub revoked_at: Option<OffsetDateTime>,
}

/// Generate a 256-bit CSPRNG URL-safe base64 token and its lowercase hex SHA-256 hash.
pub fn generate_random_secret_and_hash() -> (String, String) {
    let raw = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
    let token = URL_SAFE_NO_PAD.encode(*raw);
    let hash = hash_token(&token);
    (token, hash)
}

#[derive(FromRow)]
struct UserAuthRow {
    id: Uuid,
    login: String,
    display_name: String,
    role: String,
    quota_max_vcpus: i64,
    quota_max_memory_mib: i64,
    quota_max_disk_gib: i64,
    quota_max_running: i64,
    password_hash: Option<String>,
    totp_secret_sealed: Option<String>,
    totp_last_step: Option<i64>,
    disabled_at: Option<OffsetDateTime>,
    created_at: OffsetDateTime,
}

impl TryFrom<UserAuthRow> for UserAuthRecord {
    type Error = LabError;

    fn try_from(r: UserAuthRow) -> LabResult<Self> {
        Ok(Self {
            user: User {
                id: r.id,
                login: r.login,
                display_name: r.display_name,
                role: dec(&r.role)?,
                quota: lab_core::Quota {
                    max_vcpus: r.quota_max_vcpus as u32,
                    max_memory_mib: r.quota_max_memory_mib as u64,
                    max_disk_gib: r.quota_max_disk_gib as u64,
                    max_running: r.quota_max_running as u32,
                },
                created_at: r.created_at,
                disabled: r.disabled_at.is_some(),
                groups: Vec::new(),
            },
            password_hash: r.password_hash,
            totp_secret_sealed: r.totp_secret_sealed,
            totp_last_step: r.totp_last_step,
            disabled_at: r.disabled_at,
        })
    }
}

#[derive(FromRow)]
struct SessionRow {
    id: Uuid,
    user_id: Uuid,
    token_hash: String,
    created_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    last_seen_at: OffsetDateTime,
    revoked_at: Option<OffsetDateTime>,
}

impl SessionRow {
    fn into_session(self) -> (UserSession, String) {
        let session = UserSession {
            id: self.id,
            user_id: self.user_id,
            created_at: self.created_at,
            expires_at: self.expires_at,
            last_seen_at: self.last_seen_at,
            revoked_at: self.revoked_at,
        };
        (session, self.token_hash)
    }
}

#[derive(FromRow)]
struct InviteRow {
    id: Uuid,
    email: String,
    role: String,
    purpose: String,
    created_by: Uuid,
    expires_at: OffsetDateTime,
    used_at: Option<OffsetDateTime>,
    created_at: OffsetDateTime,
}

impl TryFrom<InviteRow> for UserInvite {
    type Error = LabError;

    fn try_from(r: InviteRow) -> LabResult<Self> {
        Ok(Self {
            id: r.id,
            email: r.email,
            role: dec(&r.role)?,
            purpose: dec(&r.purpose)?,
            created_by: r.created_by,
            created_at: r.created_at,
            expires_at: r.expires_at,
            used_at: r.used_at,
        })
    }
}

// ---------- User auth columns ----------

/// Total number of users in `users`.
pub async fn count_users(db: &Db) -> LabResult<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(db)
        .await
        .db()
}

/// Count active (non-disabled) admins.
pub async fn count_active_admins(db: &Db) -> LabResult<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE role = 'admin' AND disabled_at IS NULL")
        .fetch_one(db)
        .await
        .db()
}

/// Fetch a user and all local-auth credential/status columns by UUID.
pub async fn get_user_auth_record(db: &Db, id: Uuid) -> LabResult<Option<UserAuthRecord>> {
    let mut rec = sqlx::query_as::<_, UserAuthRow>(
        "SELECT id, login, display_name, role, quota_max_vcpus, quota_max_memory_mib,
                quota_max_disk_gib, quota_max_running, password_hash, totp_secret_sealed,
                totp_last_step, disabled_at, created_at
         FROM users WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .db()?
    .map(UserAuthRecord::try_from)
    .transpose()?;
    if let Some(ref mut r) = rec {
        r.user.groups = super::groups::list_user_group_memberships(db, r.user.id).await?;
    }
    Ok(rec)
}

/// Fetch a user and all local-auth credential/status columns by lowercased email/login.
pub async fn get_user_auth_record_by_login(
    db: &Db,
    login: &str,
) -> LabResult<Option<UserAuthRecord>> {
    let login = login.trim().to_lowercase();
    let mut rec = sqlx::query_as::<_, UserAuthRow>(
        "SELECT id, login, display_name, role, quota_max_vcpus, quota_max_memory_mib,
                quota_max_disk_gib, quota_max_running, password_hash, totp_secret_sealed,
                totp_last_step, disabled_at, created_at
         FROM users WHERE login = $1",
    )
    .bind(login)
    .fetch_optional(db)
    .await
    .db()?
    .map(UserAuthRecord::try_from)
    .transpose()?;
    if let Some(ref mut r) = rec {
        r.user.groups = super::groups::list_user_group_memberships(db, r.user.id).await?;
    }
    Ok(rec)
}

/// Returns `true` if the user has a non-null `disabled_at` timestamp, or if the user UUID does
/// not exist (fail closed).
pub async fn is_user_disabled(db: &Db, id: Uuid) -> LabResult<bool> {
    let disabled: Option<bool> =
        sqlx::query_scalar("SELECT disabled_at IS NOT NULL FROM users WHERE id = $1")
            .bind(id)
            .fetch_optional(db)
            .await
            .db()?;
    Ok(disabled.unwrap_or(true))
}

/// Create a local user account with an Argon2id password hash.
///
/// When `require_empty_table` is `true` (first-boot bootstrap), atomically checks inside the
/// `testlab:users:first_admin` advisory xact lock that zero users exist and assigns `Role::Admin`.
pub async fn create_local_user(
    db: &Db,
    login: &str,
    display_name: &str,
    role: Role,
    password_hash: &str,
    require_empty_table: bool,
) -> LabResult<User> {
    let login = login.trim().to_lowercase();
    let display = if display_name.trim().is_empty() {
        login.split('@').next().unwrap_or(&login).to_owned()
    } else {
        display_name.trim().to_owned()
    };
    let q = default_quota(db).await?;
    let id = Uuid::new_v4();
    let ts = now();

    let mut tx = db.begin().await.db()?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('testlab:users:first_admin'))")
        .execute(&mut *tx)
        .await
        .db()?;

    if require_empty_table {
        let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&mut *tx)
            .await
            .db()?;
        if existing > 0 {
            return Err(LabError::conflict(
                "Bootstrap has already been completed",
                Some("Sign in with an existing account or ask an admin for an invite link."),
            ));
        }
    }

    let eff_role = if require_empty_table {
        Role::Admin
    } else {
        role
    };

    let res = sqlx::query(
        "INSERT INTO users (id, login, display_name, role, quota_max_vcpus, quota_max_memory_mib,
                            quota_max_disk_gib, quota_max_running, password_hash, created_at, last_seen_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10)",
    )
    .bind(id)
    .bind(&login)
    .bind(&display)
    .bind(enc(&eff_role)?)
    .bind(i64::from(q.max_vcpus))
    .bind(q.max_memory_mib as i64)
    .bind(q.max_disk_gib as i64)
    .bind(i64::from(q.max_running))
    .bind(password_hash)
    .bind(ts)
    .execute(&mut *tx)
    .await;

    if let Err(e) = res {
        if is_unique_violation(&e) {
            return Err(LabError::conflict(
                format!("An account for {login} already exists"),
                Some("Sign in with your existing password or request a password reset link."),
            ));
        }
        return Err(crate::error::internal(e));
    }

    let row = sqlx::query_as::<_, UserAuthRow>(
        "SELECT id, login, display_name, role, quota_max_vcpus, quota_max_memory_mib,
                quota_max_disk_gib, quota_max_running, password_hash, totp_secret_sealed,
                totp_last_step, disabled_at, created_at
         FROM users WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .db()?;
    tx.commit().await.db()?;

    Ok(UserAuthRecord::try_from(row)?.user)
}

/// Update `users.password_hash` for an existing user.
pub async fn set_user_password_hash(db: &Db, user_id: Uuid, password_hash: &str) -> LabResult<()> {
    sqlx::query("UPDATE users SET password_hash = $2 WHERE id = $1")
        .bind(user_id)
        .bind(password_hash)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Atomically enable TOTP 2FA and replace recovery codes inside a single transaction, failing
/// with `409 Conflict` if TOTP was already enabled concurrently.
pub async fn enable_user_totp_tx(
    db: &Db,
    user_id: Uuid,
    sealed_secret: &str,
    initial_step: i64,
    code_hashes: &[String],
) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    let res = sqlx::query(
        "UPDATE users SET totp_secret_sealed = $2, totp_last_step = $3
         WHERE id = $1 AND totp_secret_sealed IS NULL",
    )
    .bind(user_id)
    .bind(sealed_secret)
    .bind(initial_step)
    .execute(&mut *tx)
    .await
    .db()?;
    if res.rows_affected() == 0 {
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = $1)")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await
            .db()?;
        if !exists {
            return Err(LabError::not_found("Your user record"));
        }
        return Err(LabError::conflict(
            "TOTP 2FA is already enabled on this account",
            Some("Disable your existing authenticator before enrolling a new one."),
        ));
    }
    sqlx::query("DELETE FROM user_totp_recovery_codes WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .db()?;
    let ts = now();
    for hash in code_hashes {
        sqlx::query(
            "INSERT INTO user_totp_recovery_codes (id, user_id, code_hash, created_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(Uuid::new_v4())
        .bind(user_id)
        .bind(hash)
        .bind(ts)
        .execute(&mut *tx)
        .await
        .db()?;
    }
    tx.commit().await.db()?;
    Ok(())
}

/// Store a `SecretBox`-sealed TOTP secret and initial replay step for `user_id`.
pub async fn set_user_totp_secret(
    db: &Db,
    user_id: Uuid,
    sealed_secret: &str,
    initial_step: i64,
) -> LabResult<()> {
    sqlx::query("UPDATE users SET totp_secret_sealed = $2, totp_last_step = $3 WHERE id = $1")
        .bind(user_id)
        .bind(sealed_secret)
        .bind(initial_step)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Clear TOTP 2FA secret, replay watermark, and all recovery codes for `user_id`.
pub async fn clear_user_totp(db: &Db, user_id: Uuid) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query("UPDATE users SET totp_secret_sealed = NULL, totp_last_step = NULL WHERE id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .db()?;
    sqlx::query("DELETE FROM user_totp_recovery_codes WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .db()?;
    tx.commit().await.db()?;
    Ok(())
}

/// Atomically advance `users.totp_last_step` to `step` only if `step` is strictly newer than
/// any previously accepted 30-second window. Returns `true` if accepted, `false` on replay.
pub async fn advance_totp_last_step(db: &Db, user_id: Uuid, step: i64) -> LabResult<bool> {
    let res = sqlx::query(
        "UPDATE users SET totp_last_step = $2
         WHERE id = $1 AND (totp_last_step IS NULL OR totp_last_step < $2)",
    )
    .bind(user_id)
    .bind(step)
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() == 1)
}

/// Enable (`disabled = false`) or disable (`disabled = true`) a user account inside a
/// transaction guarded by [`super::ADMIN_ROLE_GUARD_LOCK`], refusing to disable the last active admin.
pub async fn set_user_disabled_checked(
    db: &Db,
    user_id: Uuid,
    disabled: bool,
) -> LabResult<Option<OffsetDateTime>> {
    let mut tx = db.begin().await.db()?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(super::ADMIN_ROLE_GUARD_LOCK)
        .execute(&mut *tx)
        .await
        .db()?;
    let current: Option<(String, Option<OffsetDateTime>)> =
        sqlx::query_as("SELECT role, disabled_at FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await
            .db()?;
    let Some((role, current_disabled_at)) = current else {
        return Err(LabError::not_found("That user"));
    };
    if disabled && role == "admin" && current_disabled_at.is_none() {
        let active_admins: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM users WHERE role = 'admin' AND disabled_at IS NULL",
        )
        .fetch_one(&mut *tx)
        .await
        .db()?;
        if active_admins <= 1 {
            return Err(LabError::invalid(
                "Testlab needs at least one active admin",
                Some("Promote another user to admin before disabling this account."),
            ));
        }
    }
    let ts = disabled.then(now);
    sqlx::query("UPDATE users SET disabled_at = $2 WHERE id = $1")
        .bind(user_id)
        .bind(ts)
        .execute(&mut *tx)
        .await
        .db()?;
    tx.commit().await.db()?;
    Ok(ts)
}

/// Enable (`disabled = false`) or disable (`disabled = true`) a user account.
pub async fn set_user_disabled(
    db: &Db,
    user_id: Uuid,
    disabled: bool,
) -> LabResult<Option<OffsetDateTime>> {
    let ts = disabled.then(now);
    sqlx::query("UPDATE users SET disabled_at = $2 WHERE id = $1")
        .bind(user_id)
        .bind(ts)
        .execute(db)
        .await
        .db()?;
    Ok(ts)
}

/// Revoke every non-revoked API token owned by `user_id`. Returns the count revoked.
pub async fn revoke_all_api_tokens_for_user(db: &Db, user_id: Uuid) -> LabResult<u64> {
    let res = sqlx::query(
        "UPDATE api_tokens SET revoked_at = $2 WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .bind(now())
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected())
}

// ---------- user_sessions ----------

/// Create a new DB-backed revocable session for `user_id` and return `(session, raw_cookie_token)`.
pub async fn create_session(
    db: &Db,
    user_id: Uuid,
    ttl: Duration,
) -> LabResult<(UserSession, String)> {
    let id = Uuid::new_v4();
    let created_at = now();
    let expires_at = created_at + ttl;
    let (raw_token, token_hash) = generate_random_secret_and_hash();

    sqlx::query(
        "INSERT INTO user_sessions (id, user_id, token_hash, created_at, expires_at, last_seen_at)
         VALUES ($1, $2, $3, $4, $5, $4)",
    )
    .bind(id)
    .bind(user_id)
    .bind(&token_hash)
    .bind(created_at)
    .bind(expires_at)
    .execute(db)
    .await
    .db()?;

    let session = UserSession {
        id,
        user_id,
        created_at,
        expires_at,
        last_seen_at: created_at,
        revoked_at: None,
    };
    Ok((session, raw_token))
}

/// Look up a session by its SHA-256 hex digest, returning `(session, stored_hash)` for
/// constant-time verification.
pub async fn find_session_by_hash(db: &Db, hash: &str) -> LabResult<Option<(UserSession, String)>> {
    let row = sqlx::query_as::<_, SessionRow>("SELECT * FROM user_sessions WHERE token_hash = $1")
        .bind(hash)
        .fetch_optional(db)
        .await
        .db()?;
    Ok(row.map(SessionRow::into_session))
}

/// Debounced update of `user_sessions.last_seen_at` (at most once per 60s).
pub async fn touch_session_last_seen(db: &Db, session_id: Uuid) -> LabResult<bool> {
    let current = now();
    let cutoff = current - Duration::seconds(SESSION_LAST_SEEN_DEBOUNCE_SECS);
    let res = sqlx::query(
        "UPDATE user_sessions SET last_seen_at = $2
         WHERE id = $1 AND revoked_at IS NULL AND last_seen_at < $3",
    )
    .bind(session_id)
    .bind(current)
    .bind(cutoff)
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() > 0)
}

/// List non-revoked, non-expired sessions for `user_id` (newest first).
pub async fn list_active_sessions_for_user(db: &Db, user_id: Uuid) -> LabResult<Vec<UserSession>> {
    let rows = sqlx::query_as::<_, SessionRow>(
        "SELECT * FROM user_sessions
         WHERE user_id = $1 AND revoked_at IS NULL AND expires_at > $2
         ORDER BY created_at DESC",
    )
    .bind(user_id)
    .bind(now())
    .fetch_all(db)
    .await
    .db()?;
    Ok(rows.into_iter().map(|r| r.into_session().0).collect())
}

/// Fetch one session by UUID.
pub async fn get_session(db: &Db, session_id: Uuid) -> LabResult<Option<UserSession>> {
    let row = sqlx::query_as::<_, SessionRow>("SELECT * FROM user_sessions WHERE id = $1")
        .bind(session_id)
        .fetch_optional(db)
        .await
        .db()?;
    Ok(row.map(|r| r.into_session().0))
}

/// Revoke a single session by UUID. Returns `true` if a non-revoked row was updated.
pub async fn revoke_session(db: &Db, session_id: Uuid) -> LabResult<bool> {
    let res = sqlx::query(
        "UPDATE user_sessions SET revoked_at = $2 WHERE id = $1 AND revoked_at IS NULL",
    )
    .bind(session_id)
    .bind(now())
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() > 0)
}

/// Revoke every active session for `user_id`. Returns the count revoked.
pub async fn revoke_sessions_for_user(db: &Db, user_id: Uuid) -> LabResult<u64> {
    let res = sqlx::query(
        "UPDATE user_sessions SET revoked_at = $2 WHERE user_id = $1 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .bind(now())
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected())
}

/// Revoke all active sessions for `user_id` except `keep_session_id`.
pub async fn revoke_other_sessions_for_user(
    db: &Db,
    user_id: Uuid,
    keep_session_id: Option<Uuid>,
) -> LabResult<u64> {
    let Some(keep) = keep_session_id else {
        return revoke_sessions_for_user(db, user_id).await;
    };
    let res = sqlx::query(
        "UPDATE user_sessions SET revoked_at = $2
         WHERE user_id = $1 AND id <> $3 AND revoked_at IS NULL",
    )
    .bind(user_id)
    .bind(now())
    .bind(keep)
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected())
}

// ---------- user_invites ----------

/// Create a single-use invite or password-reset record and return `(metadata, raw_token)`.
pub async fn create_invite(
    db: &Db,
    email: &str,
    role: Role,
    purpose: InvitePurpose,
    created_by: Uuid,
    expires_at: OffsetDateTime,
) -> LabResult<(UserInvite, String)> {
    let id = Uuid::new_v4();
    let email = email.trim().to_lowercase();
    let created_at = now();
    let (raw_token, token_hash) = generate_random_secret_and_hash();

    sqlx::query(
        "INSERT INTO user_invites (id, email, role, purpose, token_hash, created_by, expires_at, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(&email)
    .bind(enc(&role)?)
    .bind(enc(&purpose)?)
    .bind(&token_hash)
    .bind(created_by)
    .bind(expires_at)
    .bind(created_at)
    .execute(db)
    .await
    .db()?;

    let invite = UserInvite {
        id,
        email,
        role,
        purpose,
        created_by,
        created_at,
        expires_at,
        used_at: None,
    };
    Ok((invite, raw_token))
}

/// List all invites (newest first).
pub async fn list_invites(db: &Db) -> LabResult<Vec<UserInvite>> {
    let rows = sqlx::query_as::<_, InviteRow>(
        "SELECT id, email, role, purpose, created_by, expires_at, used_at, created_at
         FROM user_invites ORDER BY created_at DESC",
    )
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter().map(UserInvite::try_from).collect()
}

/// Delete/revoke an unused invite by UUID. Returns `true` if a row was deleted.
pub async fn revoke_invite(db: &Db, invite_id: Uuid) -> LabResult<bool> {
    let res = sqlx::query("DELETE FROM user_invites WHERE id = $1 AND used_at IS NULL")
        .bind(invite_id)
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected() > 0)
}

/// Atomically consume a single-use invite/password-reset token for the expected `purpose`.
///
/// Returns `Ok(Some(invite))` on first valid redemption, or `Ok(None)` if unknown, wrong purpose,
/// already used, or expired.
pub async fn consume_invite(
    db: &Db,
    raw_token: &str,
    expected_purpose: InvitePurpose,
) -> LabResult<Option<UserInvite>> {
    let token_hash = hash_token(raw_token.trim());
    let now_ts = now();
    let row = sqlx::query_as::<_, InviteRow>(
        "UPDATE user_invites SET used_at = $2
         WHERE token_hash = $1 AND purpose = $3 AND used_at IS NULL AND expires_at > $2
         RETURNING id, email, role, purpose, created_by, expires_at, used_at, created_at",
    )
    .bind(&token_hash)
    .bind(now_ts)
    .bind(enc(&expected_purpose)?)
    .fetch_optional(db)
    .await
    .db()?;
    row.map(UserInvite::try_from).transpose()
}

// ---------- user_totp_recovery_codes ----------

/// Replace all TOTP recovery code hashes for `user_id` inside a transaction.
pub async fn replace_recovery_codes(
    db: &Db,
    user_id: Uuid,
    code_hashes: &[String],
) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query("DELETE FROM user_totp_recovery_codes WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .db()?;
    let ts = now();
    for hash in code_hashes {
        sqlx::query(
            "INSERT INTO user_totp_recovery_codes (id, user_id, code_hash, created_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(Uuid::new_v4())
        .bind(user_id)
        .bind(hash)
        .bind(ts)
        .execute(&mut *tx)
        .await
        .db()?;
    }
    tx.commit().await.db()?;
    Ok(())
}

/// Atomically consume a single-use TOTP recovery code hash for `user_id`.
/// Returns `true` if a matching unused code existed and was marked used.
pub async fn consume_recovery_code(db: &Db, user_id: Uuid, code_hash: &str) -> LabResult<bool> {
    let res = sqlx::query(
        "UPDATE user_totp_recovery_codes SET used_at = $3
         WHERE user_id = $1 AND code_hash = $2 AND used_at IS NULL",
    )
    .bind(user_id)
    .bind(code_hash)
    .bind(now())
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() == 1)
}

/// Count remaining unused TOTP recovery codes for `user_id`.
pub async fn count_remaining_recovery_codes(db: &Db, user_id: Uuid) -> LabResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_totp_recovery_codes WHERE user_id = $1 AND used_at IS NULL",
    )
    .bind(user_id)
    .fetch_one(db)
    .await
    .db()?;
    Ok(n as u32)
}
