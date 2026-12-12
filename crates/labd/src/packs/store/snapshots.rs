//! Snapshot capture, snapshot restore, and clone-copy persistence for `machine_packs`.

use std::collections::{BTreeMap, BTreeSet};

use lab_core::{HealthState, LabResult, SnapshotPackState};
use sqlx::FromRow;
use uuid::Uuid;

use super::machine_packs::{UpsertMachinePack, upsert_machine_pack};
use crate::db::{Db, DbExt, dec, enc, now};

/// Capture the current pack states of `machine_id` for `snapshot_meta.packs_snapshot_json`.
pub async fn snapshot_packs_for_machine(
    db: &Db,
    machine_id: Uuid,
) -> LabResult<Vec<SnapshotPackState>> {
    #[derive(FromRow)]
    struct Row {
        pack_id: Uuid,
        profile_id: Option<Uuid>,
        state: String,
        healthy: bool,
        deferred_start: bool,
        version: Option<String>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT pack_id, profile_id, state, healthy, deferred_start, version
         FROM machine_packs WHERE machine_id = $1 ORDER BY pack_id",
    )
    .bind(machine_id)
    .fetch_all(db)
    .await
    .db()?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let state: HealthState = dec(&r.state)?;
        let normalized = match state {
            HealthState::Installing => HealthState::NotInstalled,
            other => other,
        };
        out.push(SnapshotPackState {
            pack_id: r.pack_id,
            profile_id: r.profile_id,
            state: normalized,
            healthy: r.healthy && normalized == HealthState::Installed,
            deferred_start: r.deferred_start && normalized == HealthState::Installed,
            version: if normalized == HealthState::NotInstalled {
                None
            } else {
                r.version
            },
        });
    }
    Ok(out)
}

/// Restore `machine_packs` (and clear guided ticks for absent packs) after reverting to a snapshot.
pub async fn restore_packs_from_snapshot(
    db: &Db,
    machine_id: Uuid,
    snap_name: &str,
    recorded: Option<Vec<SnapshotPackState>>,
) -> LabResult<()> {
    let ts = now();
    let mut tx = db.begin().await.db()?;

    match recorded {
        Some(entries) => {
            let mut present_pack_ids = BTreeSet::new();
            for entry in &entries {
                let normalized = match entry.state {
                    HealthState::Installing => HealthState::NotInstalled,
                    other => other,
                };
                if normalized != HealthState::NotInstalled {
                    present_pack_ids.insert(entry.pack_id);
                }
                // Check pack still exists before upserting.
                let pack_exists: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM software_packs WHERE id = $1)")
                        .bind(entry.pack_id)
                        .fetch_one(&mut *tx)
                        .await
                        .db()?;
                if !pack_exists {
                    continue;
                }
                let profile_id = if let Some(pid) = entry.profile_id {
                    let exists: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM pack_profiles WHERE id = $1)",
                    )
                    .bind(pid)
                    .fetch_one(&mut *tx)
                    .await
                    .db()?;
                    exists.then_some(pid)
                } else {
                    None
                };
                sqlx::query(
                    "INSERT INTO machine_packs (
                         machine_id, pack_id, profile_id, state, healthy, deferred_start,
                         version, summary, health_json, updated_at
                     )
                     VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, NULL, $8)
                     ON CONFLICT (machine_id, pack_id)
                     DO UPDATE SET
                         profile_id = EXCLUDED.profile_id,
                         state = EXCLUDED.state,
                         healthy = EXCLUDED.healthy,
                         deferred_start = EXCLUDED.deferred_start,
                         version = EXCLUDED.version,
                         summary = NULL,
                         health_json = NULL,
                         updated_at = EXCLUDED.updated_at",
                )
                .bind(machine_id)
                .bind(entry.pack_id)
                .bind(profile_id)
                .bind(enc(&normalized)?)
                .bind(entry.healthy && normalized == HealthState::Installed)
                .bind(entry.deferred_start && normalized == HealthState::Installed)
                .bind(if normalized == HealthState::NotInstalled {
                    None
                } else {
                    entry.version.clone()
                })
                .bind(ts)
                .execute(&mut *tx)
                .await
                .db()?;
            }

            // Any pack currently recorded on the machine that is absent from the snapshot resets to not_installed.
            let existing_ids: Vec<Uuid> =
                sqlx::query_scalar("SELECT pack_id FROM machine_packs WHERE machine_id = $1")
                    .bind(machine_id)
                    .fetch_all(&mut *tx)
                    .await
                    .db()?;
            for pid in existing_ids {
                if !present_pack_ids.contains(&pid) {
                    sqlx::query(
                        "UPDATE machine_packs
                         SET state = 'not_installed', healthy = FALSE, deferred_start = FALSE,
                             version = NULL, summary = NULL, health_json = NULL, updated_at = $3
                         WHERE machine_id = $1 AND pack_id = $2",
                    )
                    .bind(machine_id)
                    .bind(pid)
                    .bind(ts)
                    .execute(&mut *tx)
                    .await
                    .db()?;
                    sqlx::query(
                        "DELETE FROM machine_pack_steps WHERE machine_id = $1 AND pack_id = $2",
                    )
                    .bind(machine_id)
                    .bind(pid)
                    .execute(&mut *tx)
                    .await
                    .db()?;
                }
            }
        }
        None => {
            // Legacy/untagged snapshot (not in snapshot_meta):
            // `clean` resets all packs to not_installed; `before-<slug>` resets that slug's pack.
            if snap_name == crate::services::machines::CLEAN_SNAPSHOT {
                sqlx::query(
                    "UPDATE machine_packs
                     SET state = 'not_installed', healthy = FALSE, deferred_start = FALSE,
                         version = NULL, summary = NULL, health_json = NULL, updated_at = $2
                     WHERE machine_id = $1",
                )
                .bind(machine_id)
                .bind(ts)
                .execute(&mut *tx)
                .await
                .db()?;
                sqlx::query("DELETE FROM machine_pack_steps WHERE machine_id = $1")
                    .bind(machine_id)
                    .execute(&mut *tx)
                    .await
                    .db()?;
            } else if let Some(slug) = snap_name.strip_prefix("before-")
                && let Some(pid) = sqlx::query_scalar::<_, Uuid>(
                    "SELECT id FROM software_packs WHERE LOWER(slug) = LOWER($1)",
                )
                .bind(slug)
                .fetch_optional(&mut *tx)
                .await
                .db()?
            {
                sqlx::query(
                    "UPDATE machine_packs
                     SET state = 'not_installed', healthy = FALSE, deferred_start = FALSE,
                         version = NULL, summary = NULL, health_json = NULL, updated_at = $3
                     WHERE machine_id = $1 AND pack_id = $2",
                )
                .bind(machine_id)
                .bind(pid)
                .bind(ts)
                .execute(&mut *tx)
                .await
                .db()?;
                sqlx::query(
                    "DELETE FROM machine_pack_steps WHERE machine_id = $1 AND pack_id = $2",
                )
                .bind(machine_id)
                .bind(pid)
                .execute(&mut *tx)
                .await
                .db()?;
            }
        }
    }

    tx.commit().await.db()?;
    Ok(())
}

/// Copy `machine_packs` rows from a source machine (or a named snapshot of it) to a forked child,
/// normalizing transient `installing` states to `not_installed`.
pub async fn copy_packs_for_clone(
    db: &Db,
    source_machine_id: Uuid,
    source_snapshot: Option<&str>,
    child_machine_id: Uuid,
) -> LabResult<()> {
    let states = if let Some(snap) = source_snapshot {
        match crate::db::snapshot_packs(db, source_machine_id, snap).await? {
            Some(list) => list,
            None => snapshot_packs_for_machine(db, source_machine_id).await?,
        }
    } else {
        snapshot_packs_for_machine(db, source_machine_id).await?
    };

    for s in states {
        if s.state == HealthState::NotInstalled {
            continue;
        }
        let pack_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM software_packs WHERE id = $1)")
                .bind(s.pack_id)
                .fetch_one(db)
                .await
                .db()?;
        if !pack_exists {
            continue;
        }
        upsert_machine_pack(
            db,
            &UpsertMachinePack {
                machine_id: child_machine_id,
                pack_id: s.pack_id,
                profile_id: s.profile_id,
                state: s.state,
                healthy: s.healthy,
                deferred_start: s.deferred_start,
                version: s.version,
                summary: None,
                health: None,
                options: BTreeMap::new(),
                installed_at: Some(now()),
                checked_at: None,
            },
        )
        .await?;
    }
    Ok(())
}
