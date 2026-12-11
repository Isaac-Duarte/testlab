//! Machine archive persistence (`machine_archives` table).

use lab_core::{LabResult, MachineState};
use uuid::Uuid;

use super::{Db, DbExt, enc, fmt_ts, now};
use crate::error::internal;

/// Record that a machine now lives in the archive at `a.path` and mark it archived.
pub async fn set_archive(db: &Db, id: Uuid, a: &lab_core::MachineArchive) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query(
        "INSERT INTO machine_archives (machine_id, path, size_bytes, archived_at, snapshots_json)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (machine_id) DO UPDATE SET path = EXCLUDED.path,
             size_bytes = EXCLUDED.size_bytes, archived_at = EXCLUDED.archived_at,
             snapshots_json = EXCLUDED.snapshots_json",
    )
    .bind(id.to_string())
    .bind(&a.path)
    .bind(a.size_bytes as i64)
    .bind(fmt_ts(a.archived_at))
    .bind(serde_json::to_string(&a.snapshots).map_err(internal)?)
    .execute(&mut *tx)
    .await
    .db()?;
    sqlx::query(
        "UPDATE machines SET state = 'archived', state_changed_at = $2, ip_address = NULL,
                             disk_used_bytes = NULL, idle_stopped_hours = NULL,
                             restore_target_node_id = NULL
         WHERE id = $1",
    )
    .bind(id.to_string())
    .bind(fmt_ts(now()))
    .execute(&mut *tx)
    .await
    .db()?;
    sqlx::query("DELETE FROM snapshot_meta WHERE machine_id = $1")
        .bind(id.to_string())
        .execute(&mut *tx)
        .await
        .db()?;
    tx.commit().await.db()
}

/// Remove the archive row after restoring a machine and set its new state.
pub async fn clear_archive(db: &Db, id: Uuid, state: &MachineState) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query("DELETE FROM machine_archives WHERE machine_id = $1")
        .bind(id.to_string())
        .execute(&mut *tx)
        .await
        .db()?;
    sqlx::query(
        "UPDATE machines SET state = $2, state_changed_at = $3, idle_stopped_hours = NULL,
                             restore_target_node_id = NULL
         WHERE id = $1",
    )
    .bind(id.to_string())
    .bind(enc(state)?)
    .bind(fmt_ts(now()))
    .execute(&mut *tx)
    .await
    .db()?;
    tx.commit().await.db()
}

/// List `(machine_id, archive_path)` pairs for machines currently undergoing a restore assigned
/// to `node_id` (`machines.restore_target_node_id = node_id`, §8.2 scoped artifact authorization).
pub async fn list_restoring_archives_for_node(
    db: &Db,
    node_id: &str,
) -> LabResult<Vec<(Uuid, String)>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.id, a.path
         FROM machines m
         JOIN machine_archives a ON a.machine_id = m.id
         WHERE m.restore_target_node_id = $1",
    )
    .bind(node_id)
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(|(id, path)| Ok((Uuid::parse_str(&id).map_err(internal)?, path)))
        .collect()
}
