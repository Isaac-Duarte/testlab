//! Audit log persistence (`audit_log` table).

use lab_core::{AuditEntry, AuditPage, LabError, LabResult, User};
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
    .bind(user.map_or("labd", |u| u.login.as_str()))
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

impl TryFrom<AuditRow> for AuditEntry {
    type Error = LabError;

    fn try_from(r: AuditRow) -> LabResult<Self> {
        Ok(Self {
            id: r.id,
            at: parse_ts(&r.at)?,
            user_id: r.user_id.as_deref().map(uuid).transpose()?,
            user_login: r.user_login,
            action: r.action,
            target_kind: r.target_kind,
            target_id: r.target_id,
            detail: serde_json::from_str(&r.detail_json).unwrap_or(serde_json::Value::Null),
        })
    }
}

/// Newest first, optionally filtered to entries about one `target_id`.
pub async fn list_audit(
    db: &Db,
    target_id: Option<&str>,
    limit: u32,
) -> LabResult<Vec<AuditEntry>> {
    list_audit_offset(db, target_id, limit, 0).await
}

/// Newest first with offset, optionally filtered to entries about one `target_id`.
pub async fn list_audit_offset(
    db: &Db,
    target_id: Option<&str>,
    limit: u32,
    offset: u32,
) -> LabResult<Vec<AuditEntry>> {
    let rows = if let Some(target_id) = target_id {
        sqlx::query_as::<_, AuditRow>(
            "SELECT * FROM audit_log WHERE target_id = ?1 ORDER BY id DESC LIMIT ?2 OFFSET ?3",
        )
        .bind(target_id)
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(db)
        .await
        .db()?
    } else {
        sqlx::query_as::<_, AuditRow>("SELECT * FROM audit_log ORDER BY id DESC LIMIT ?1 OFFSET ?2")
            .bind(i64::from(limit))
            .bind(i64::from(offset))
            .fetch_all(db)
            .await
            .db()?
    };
    rows.into_iter().map(AuditEntry::try_from).collect()
}

/// One page of audit entries, newest first, optionally filtered to one `target_id`.
///
/// Runs `COUNT(*)` and `SELECT ... LIMIT ? OFFSET ?` inside a single SQLite read transaction
/// so `total` and `items` come from the same WAL snapshot. Branches on `target_id` so SQLite
/// uses the `audit_target_id` index when filtering by target.
pub async fn list_audit_page(
    db: &Db,
    target_id: Option<&str>,
    limit: u32,
    offset: u32,
) -> LabResult<AuditPage> {
    let mut tx = db.begin().await.db()?;
    let (total, rows) = if let Some(target_id) = target_id {
        let (total,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM audit_log WHERE target_id = ?1")
                .bind(target_id)
                .fetch_one(&mut *tx)
                .await
                .db()?;
        let rows = sqlx::query_as::<_, AuditRow>(
            "SELECT * FROM audit_log WHERE target_id = ?1 ORDER BY id DESC LIMIT ?2 OFFSET ?3",
        )
        .bind(target_id)
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(&mut *tx)
        .await
        .db()?;
        (total, rows)
    } else {
        let (total,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM audit_log")
            .fetch_one(&mut *tx)
            .await
            .db()?;
        let rows = sqlx::query_as::<_, AuditRow>(
            "SELECT * FROM audit_log ORDER BY id DESC LIMIT ?1 OFFSET ?2",
        )
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(&mut *tx)
        .await
        .db()?;
        (total, rows)
    };
    tx.commit().await.db()?;

    let items: Vec<AuditEntry> = rows
        .into_iter()
        .map(AuditEntry::try_from)
        .collect::<LabResult<_>>()?;
    let total = total.max(0) as u64;
    let has_more = u64::from(offset).saturating_add(items.len() as u64) < total;
    Ok(AuditPage {
        items,
        total,
        limit,
        offset,
        has_more,
    })
}
