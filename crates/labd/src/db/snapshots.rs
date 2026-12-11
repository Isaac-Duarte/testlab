//! Snapshot metadata persistence (`snapshot_meta` table).

use std::collections::HashMap;

use lab_core::{HealthState, LabResult, SnapshotPackState};
use uuid::Uuid;

use super::{Db, DbExt, fmt_ts, now};
use crate::error::internal;

/// Snapshot metadata stored per `(machine_id, name)`.
#[derive(Debug, Clone)]
pub struct SnapshotMeta {
    pub created_by: String,
    pub packs_snapshot: Vec<SnapshotPackState>,
}

/// Record who took a snapshot (replacing an older record with the same name), all software
/// pack states at that moment (`packs_snapshot_json`), and whether the machine was running.
pub async fn record_snapshot(db: &Db, machine_id: Uuid, name: &str, by: &str) -> LabResult<()> {
    let packs = crate::packs::store::snapshot_packs_for_machine(db, machine_id).await?;
    let packs_json = serde_json::to_string(&packs).map_err(internal)?;
    sqlx::query(
        "INSERT INTO snapshot_meta (machine_id, name, created_by, created_at, packs_snapshot_json, running)
         VALUES ($1, $2, $3, $4, $5::jsonb,
                 (SELECT state IN ('running', 'paused', 'starting', 'creating') FROM machines WHERE id = $1))
         ON CONFLICT (machine_id, name) DO UPDATE SET created_by = EXCLUDED.created_by,
             created_at = EXCLUDED.created_at,
             packs_snapshot_json = EXCLUDED.packs_snapshot_json,
             running = EXCLUDED.running",
    )
    .bind(machine_id.to_string())
    .bind(name)
    .bind(by)
    .bind(fmt_ts(now()))
    .bind(packs_json)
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

/// Software pack states recorded with a snapshot (`None` if not taken through Testlab).
pub async fn snapshot_packs(
    db: &Db,
    machine_id: Uuid,
    name: &str,
) -> LabResult<Option<Vec<SnapshotPackState>>> {
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT packs_snapshot_json::text FROM snapshot_meta WHERE machine_id = $1 AND name = $2",
    )
    .bind(machine_id.to_string())
    .bind(name)
    .fetch_optional(db)
    .await
    .db()?;
    raw.map(|s| serde_json::from_str(&s).map_err(internal))
        .transpose()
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

/// Snapshot name -> [`SnapshotMeta`] for every Testlab-recorded snapshot on `machine_id`.
pub async fn snapshot_meta_map(
    db: &Db,
    machine_id: Uuid,
) -> LabResult<HashMap<String, SnapshotMeta>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT name, created_by, packs_snapshot_json::text
         FROM snapshot_meta WHERE machine_id = $1",
    )
    .bind(machine_id.to_string())
    .fetch_all(db)
    .await
    .db()?;
    let mut map = HashMap::with_capacity(rows.len());
    for (name, created_by, raw_packs) in rows {
        let packs_snapshot: Vec<SnapshotPackState> =
            serde_json::from_str(&raw_packs).unwrap_or_default();
        map.insert(
            name,
            SnapshotMeta {
                created_by,
                packs_snapshot,
            },
        );
    }
    Ok(map)
}

/// Pack IDs present (`Installed` or `Degraded`) in a recorded `packs_snapshot` list.
pub fn installed_pack_ids(packs: &[SnapshotPackState]) -> Vec<Uuid> {
    packs
        .iter()
        .filter(|p| matches!(p.state, HealthState::Installed | HealthState::Degraded))
        .map(|p| p.pack_id)
        .collect()
}
