//! Audit log persistence (`audit_log` table).

use lab_core::{AuditEntry, LabResult, User};
use sqlx::FromRow;
use time::OffsetDateTime;

use super::{Db, DbExt, fmt_ts, now, parse_ts, uuid};

/// Audit entries deleted per transaction by [`delete_audit_before`].
pub const AUDIT_PRUNE_BATCH: i64 = 500;

#[derive(FromRow)]
struct AuditRow {
    id: i64,
    at: String,
    user_id: Option<String>,
    user_login: String,
    action: String,
    target_kind: String,
    target_id: Option<String>,
    detail_json: String,
}

pub async fn audit(
    db: &Db,
    user: Option<&User>,
    action: &str,
    target_kind: &str,
    target_id: Option<String>,
    detail: serde_json::Value,
) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO audit_log (at, user_id, user_login, action, target_kind, target_id, detail_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .bind(fmt_ts(now()))
    .bind(user.map(|u| u.id.to_string()))
    .bind(user.map(|u| u.login.as_str()).unwrap_or("labd"))
    .bind(action)
    .bind(target_kind)
    .bind(target_id)
    .bind(detail.to_string())
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Audit entry for autonomous daemon actions (expiry, idle stop): actor `system`.
pub async fn audit_system(
    db: &Db,
    action: &str,
    target_kind: &str,
    target_id: Option<String>,
    detail: serde_json::Value,
) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO audit_log (at, user_id, user_login, action, target_kind, target_id, detail_json)
         VALUES (?1, NULL, 'system', ?2, ?3, ?4, ?5)",
    )
    .bind(fmt_ts(now()))
    .bind(action)
    .bind(target_kind)
    .bind(target_id)
    .bind(detail.to_string())
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Delete audit entries older than `cutoff`, returning the count removed.
///
/// Deletes in batches of [`AUDIT_PRUNE_BATCH`] so a large first prune after tightening
/// retention does not hold SQLite's write lock for long.
pub async fn delete_audit_before(db: &Db, cutoff: OffsetDateTime) -> LabResult<u64> {
    let cutoff = fmt_ts(cutoff);
    let mut total = 0;
    loop {
        let r = sqlx::query(
            "DELETE FROM audit_log WHERE id IN (
                 SELECT id FROM audit_log WHERE at < ?1 ORDER BY at LIMIT ?2)",
        )
        .bind(&cutoff)
        .bind(AUDIT_PRUNE_BATCH)
        .execute(db)
        .await
        .db()?;
        total += r.rows_affected();
        if r.rows_affected() < AUDIT_PRUNE_BATCH as u64 {
            return Ok(total);
        }
        tokio::task::yield_now().await;
    }
}

/// Newest first, optionally filtered to entries about one `target_id`.
pub async fn list_audit(
    db: &Db,
    target_id: Option<&str>,
    limit: u32,
) -> LabResult<Vec<AuditEntry>> {
    sqlx::query_as::<_, AuditRow>(
        "SELECT * FROM audit_log WHERE (?1 IS NULL OR target_id = ?1) ORDER BY id DESC LIMIT ?2",
    )
    .bind(target_id)
    .bind(limit as i64)
    .fetch_all(db)
    .await
    .db()?
    .into_iter()
    .map(|r| {
        Ok(AuditEntry {
            id: r.id,
            at: parse_ts(&r.at)?,
            user_id: r.user_id.as_deref().map(uuid).transpose()?,
            user_login: r.user_login,
            action: r.action,
            target_kind: r.target_kind,
            target_id: r.target_id,
            detail: serde_json::from_str(&r.detail_json).unwrap_or(serde_json::Value::Null),
        })
    })
    .collect()
}
