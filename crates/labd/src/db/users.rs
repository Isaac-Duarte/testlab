//! User account and quota persistence (`users` table).

use lab_core::{LabError, LabResult, Quota, Role, User};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::settings::default_quota;
use super::{Db, DbExt, dec, enc, now};

#[derive(FromRow)]
struct UserRow {
    id: Uuid,
    login: String,
    display_name: String,
    role: String,
    quota_max_vcpus: i64,
    quota_max_memory_mib: i64,
    quota_max_disk_gib: i64,
    quota_max_running: i64,
    disabled_at: Option<OffsetDateTime>,
    created_at: OffsetDateTime,
}

impl TryFrom<UserRow> for User {
    type Error = LabError;
    fn try_from(r: UserRow) -> LabResult<Self> {
        Ok(Self {
            id: r.id,
            login: r.login,
            display_name: r.display_name,
            role: dec(&r.role)?,
            quota: Quota {
                max_vcpus: r.quota_max_vcpus as u32,
                max_memory_mib: r.quota_max_memory_mib as u64,
                max_disk_gib: r.quota_max_disk_gib as u64,
                max_running: r.quota_max_running as u32,
            },
            created_at: r.created_at,
            disabled: r.disabled_at.is_some(),
            groups: Vec::new(),
        })
    }
}

pub async fn get_user(db: &Db, id: Uuid) -> LabResult<Option<User>> {
    let mut user = sqlx::query_as::<_, UserRow>("SELECT * FROM users WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
        .db()?
        .map(User::try_from)
        .transpose()?;
    if let Some(ref mut u) = user {
        u.groups = super::groups::list_user_group_memberships(db, u.id).await?;
    }
    Ok(user)
}

pub async fn get_user_by_login(db: &Db, login: &str) -> LabResult<Option<User>> {
    let login = login.trim().to_lowercase();
    let mut user = sqlx::query_as::<_, UserRow>("SELECT * FROM users WHERE login = $1")
        .bind(login)
        .fetch_optional(db)
        .await
        .db()?
        .map(User::try_from)
        .transpose()?;
    if let Some(ref mut u) = user {
        u.groups = super::groups::list_user_group_memberships(db, u.id).await?;
    }
    Ok(user)
}

/// Find-or-create the user for a login email; `.1` is `true` if this call created it.
///
/// The very first user becomes admin. Under PostgreSQL `READ COMMITTED`, two simultaneous first
/// sign-ins could both evaluate `EXISTS (SELECT 1 FROM users)` as false; we serialize first-user
/// creation with `pg_advisory_xact_lock(hashtext('testlab:users:first_admin'))` (§4.3).
pub async fn upsert_user(db: &Db, login: &str, display_name: &str) -> LabResult<(User, bool)> {
    let login = login.trim().to_lowercase();
    if let Some(u) = get_user_by_login(db, &login).await? {
        if u.display_name != display_name && !display_name.is_empty() {
            sqlx::query("UPDATE users SET display_name = $2, last_seen_at = $3 WHERE id = $1")
                .bind(u.id)
                .bind(display_name)
                .bind(now())
                .execute(db)
                .await
                .db()?;
            return Ok((
                User {
                    display_name: display_name.to_owned(),
                    ..u
                },
                false,
            ));
        }
        return Ok((u, false));
    }
    let q = default_quota(db).await?;
    let ts = now();
    let display = if display_name.is_empty() {
        login.split('@').next().unwrap_or(&login).to_owned()
    } else {
        display_name.to_owned()
    };

    let mut tx = db.begin().await.db()?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('testlab:users:first_admin'))")
        .execute(&mut *tx)
        .await
        .db()?;

    let res = sqlx::query(
        "INSERT INTO users (id, login, display_name, role, quota_max_vcpus, quota_max_memory_mib,
                            quota_max_disk_gib, quota_max_running, created_at, last_seen_at)
         VALUES ($1, $2, $3,
                 CASE WHEN EXISTS (SELECT 1 FROM users) THEN 'member' ELSE 'admin' END,
                 $4, $5, $6, $7, $8, $8)
         ON CONFLICT (login) DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(&login)
    .bind(&display)
    .bind(i64::from(q.max_vcpus))
    .bind(q.max_memory_mib as i64)
    .bind(q.max_disk_gib as i64)
    .bind(i64::from(q.max_running))
    .bind(ts)
    .execute(&mut *tx)
    .await
    .db()?;

    let row = sqlx::query_as::<_, UserRow>("SELECT * FROM users WHERE login = $1")
        .bind(&login)
        .fetch_optional(&mut *tx)
        .await
        .db()?
        .ok_or_else(|| LabError::Other("user vanished after insert".into()))?;
    tx.commit().await.db()?;

    Ok((User::try_from(row)?, res.rows_affected() == 1))
}

pub async fn list_users(db: &Db) -> LabResult<Vec<User>> {
    let mut users: Vec<User> =
        sqlx::query_as::<_, UserRow>("SELECT * FROM users ORDER BY created_at")
            .fetch_all(db)
            .await
            .db()?
            .into_iter()
            .map(User::try_from)
            .collect::<LabResult<Vec<_>>>()?;
    if !users.is_empty() {
        let mut by_user = super::groups::list_all_user_group_memberships(db).await?;
        for u in &mut users {
            if let Some(groups) = by_user.remove(&u.id) {
                u.groups = groups;
            }
        }
    }
    Ok(users)
}

/// Atomically update a user's role and quota inside a transaction guarded by
/// [`super::ADMIN_ROLE_GUARD_LOCK`], refusing to demote the last active admin.
pub async fn update_user_checked(db: &Db, id: Uuid, role: &Role, quota: &Quota) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(super::ADMIN_ROLE_GUARD_LOCK)
        .execute(&mut *tx)
        .await
        .db()?;
    let current: Option<(String, Option<time::OffsetDateTime>)> =
        sqlx::query_as("SELECT role, disabled_at FROM users WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .db()?;
    let Some((current_role, current_disabled_at)) = current else {
        return Err(LabError::not_found("That user"));
    };
    if current_role == "admin" && *role != Role::Admin && current_disabled_at.is_none() {
        let active_admins: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM users WHERE role = 'admin' AND disabled_at IS NULL",
        )
        .fetch_one(&mut *tx)
        .await
        .db()?;
        if active_admins <= 1 {
            return Err(LabError::invalid(
                "Testlab needs at least one admin",
                Some("Make someone else an admin first."),
            ));
        }
    }
    sqlx::query(
        "UPDATE users SET role = $2, quota_max_vcpus = $3, quota_max_memory_mib = $4,
                          quota_max_disk_gib = $5, quota_max_running = $6 WHERE id = $1",
    )
    .bind(id)
    .bind(enc(role)?)
    .bind(i64::from(quota.max_vcpus))
    .bind(quota.max_memory_mib as i64)
    .bind(quota.max_disk_gib as i64)
    .bind(i64::from(quota.max_running))
    .execute(&mut *tx)
    .await
    .db()?;
    tx.commit().await.db()?;
    Ok(())
}

pub async fn update_user(db: &Db, id: Uuid, role: &Role, quota: &Quota) -> LabResult<()> {
    sqlx::query(
        "UPDATE users SET role = $2, quota_max_vcpus = $3, quota_max_memory_mib = $4,
                          quota_max_disk_gib = $5, quota_max_running = $6 WHERE id = $1",
    )
    .bind(id)
    .bind(enc(role)?)
    .bind(i64::from(quota.max_vcpus))
    .bind(quota.max_memory_mib as i64)
    .bind(quota.max_disk_gib as i64)
    .bind(i64::from(quota.max_running))
    .execute(db)
    .await
    .db()?;
    Ok(())
}

pub async fn count_admins(db: &Db) -> LabResult<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE role = 'admin'")
        .fetch_one(db)
        .await
        .db()
}

/// The earliest active (non-disabled) admin: owner of machines the reconciler imports.
pub async fn first_admin(db: &Db) -> LabResult<Option<User>> {
    sqlx::query_as::<_, UserRow>(
        "SELECT * FROM users WHERE role = 'admin' AND disabled_at IS NULL ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(db)
    .await
    .db()?
    .map(User::try_from)
    .transpose()
}
