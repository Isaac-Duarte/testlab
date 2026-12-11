//! Snapshot metadata persistence (`snapshot_meta` table).

use std::collections::HashMap;

use lab_core::LabResult;
use uuid::Uuid;

use super::{Db, DbExt, dec, fmt_ts, now};

/// Record who took a snapshot (replacing an older record with the same name), the
/// machine's agent state at that moment, and whether it was running.
pub async fn record_snapshot(db: &Db, machine_id: Uuid, name: &str, by: &str) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO snapshot_meta (machine_id, name, created_by, created_at, agent_state, running)
         VALUES ($1, $2, $3, $4, (SELECT agent_state FROM machines WHERE id = $1),
                 (SELECT state IN ('running', 'paused', 'starting', 'creating') FROM machines WHERE id = $1))
         ON CONFLICT (machine_id, name) DO UPDATE SET created_by = EXCLUDED.created_by,
             created_at = EXCLUDED.created_at, agent_state = EXCLUDED.agent_state,
             running = EXCLUDED.running",
    )
    .bind(machine_id.to_string())
    .bind(name)
    .bind(by)
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Whether the machine was running when the snapshot was taken through Testlab; `None` when
/// unknown (e.g. taken outside Testlab or predating state tracking).
pub async fn snapshot_was_running(
    db: &Db,
    machine_id: Uuid,
    name: &str,
) -> LabResult<Option<bool>> {
    let v: Option<Option<bool>> =
        sqlx::query_scalar("SELECT running FROM snapshot_meta WHERE machine_id = $1 AND name = $2")
            .bind(machine_id.to_string())
            .bind(name)
            .fetch_optional(db)
            .await
            .db()?;
    Ok(v.flatten())
}

/// The agent state recorded with a snapshot (`None` if not taken through Testlab).
pub async fn snapshot_agent_state(
    db: &Db,
    machine_id: Uuid,
    name: &str,
) -> LabResult<Option<lab_core::AgentState>> {
    let v: Option<Option<String>> = sqlx::query_scalar(
        "SELECT agent_state FROM snapshot_meta WHERE machine_id = $1 AND name = $2",
    )
    .bind(machine_id.to_string())
    .bind(name)
    .fetch_optional(db)
    .await
    .db()?;
    v.flatten().as_deref().map(dec).transpose()
}

pub async fn forget_snapshot(db: &Db, machine_id: Uuid, name: &str) -> LabResult<()> {
    sqlx::query("DELETE FROM snapshot_meta WHERE machine_id = $1 AND name = $2")
        .bind(machine_id.to_string())
        .bind(name)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Snapshot name -> login of whoever took it through Testlab.
pub async fn snapshot_creators(db: &Db, machine_id: Uuid) -> LabResult<HashMap<String, String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT name, created_by FROM snapshot_meta WHERE machine_id = $1")
            .bind(machine_id.to_string())
            .fetch_all(db)
            .await
            .db()?;
    Ok(rows.into_iter().collect())
}
