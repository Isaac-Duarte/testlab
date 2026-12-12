//! PostgreSQL CRUD, hydration, log metadata, and guided step state for `machine_packs` and
//! `machine_pack_steps`.

use std::collections::{BTreeMap, HashMap, HashSet};

use lab_core::{
    HealthState, LabError, LabResult, MachinePackDetail, MachinePackSummary, OsFamily,
    PackGuidedStepState, PackLogsInfo, PackManifest, PackMode, PackOsOverrides, SnapshotPackState,
    StructuredHealthResult,
};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db::{Db, DbExt, dec, enc, now};

#[derive(FromRow)]
struct MachinePackRow {
    machine_id: Uuid,
    pack_id: Uuid,
    pack_slug: String,
    pack_name: String,
    manifest_json: Json<PackManifest>,
    profile_id: Option<Uuid>,
    profile_name: Option<String>,
    profile_os_overrides_json: Option<Json<PackOsOverrides>>,
    machine_os: String,
    state: String,
    healthy: bool,
    deferred_start: bool,
    version: Option<String>,
    summary: Option<String>,
    health_json: Option<Json<StructuredHealthResult>>,
    options_json: Json<BTreeMap<String, serde_json::Value>>,
    installed_at: Option<OffsetDateTime>,
    checked_at: Option<OffsetDateTime>,
    logs_job_id: Option<Uuid>,
    logs_collected_at: Option<OffsetDateTime>,
    logs_size_bytes: Option<i64>,
    updated_at: OffsetDateTime,
}

#[derive(FromRow)]
struct StepRow {
    step_index: i32,
    done_by_login: String,
    done_at: OffsetDateTime,
}

const MACHINE_PACK_SELECT: &str = "SELECT mp.machine_id, mp.pack_id, p.slug AS pack_slug,
    p.name AS pack_name, p.manifest_json,
    mp.profile_id, pp.name AS profile_name,
    pp.os_overrides_json AS profile_os_overrides_json,
    m.os AS machine_os,
    mp.state, mp.healthy, mp.deferred_start, mp.version, mp.summary,
    mp.health_json, mp.options_json,
    mp.installed_at, mp.checked_at,
    mp.logs_job_id, mp.logs_collected_at, mp.logs_size_bytes,
    mp.updated_at
    FROM machine_packs mp
    JOIN software_packs p ON p.id = mp.pack_id
    JOIN machines m ON m.id = mp.machine_id
    LEFT JOIN pack_profiles pp ON pp.id = mp.profile_id";

/// Resolve effective [`PackMode`] and guided step texts for `(manifest, profile_overrides, os)`.
pub fn effective_mode_and_steps(
    manifest: &PackManifest,
    os_overrides: Option<&PackOsOverrides>,
    os: OsFamily,
) -> (PackMode, Vec<String>) {
    let base = manifest.os.get(os);
    let ov = os_overrides.and_then(|o| o.get(os));
    let mode = ov
        .and_then(|o| o.mode)
        .or_else(|| base.map(|b| b.mode))
        .unwrap_or(PackMode::Off);
    let steps = ov
        .and_then(|o| o.guided_steps.clone())
        .or_else(|| base.and_then(|b| b.guided.as_ref().map(|g| g.steps.clone())))
        .unwrap_or_default();
    (mode, steps)
}

async fn clean_snapshot_pack_ids(db: &Db, machine_id: Uuid) -> LabResult<HashSet<Uuid>> {
    let raw: Option<Json<Vec<SnapshotPackState>>> = sqlx::query_scalar(
        "SELECT packs_snapshot_json FROM snapshot_meta WHERE machine_id = $1 AND name = 'clean'",
    )
    .bind(machine_id)
    .fetch_optional(db)
    .await
    .db()?;
    let Some(entries) = raw else {
        return Ok(HashSet::new());
    };
    Ok(entries
        .0
        .into_iter()
        .filter(|e| matches!(e.state, HealthState::Installed | HealthState::Degraded))
        .map(|e| e.pack_id)
        .collect())
}

async fn hydrate_machine_pack_detail(
    db: &Db,
    row: MachinePackRow,
    clean_ids: &HashSet<Uuid>,
) -> LabResult<MachinePackDetail> {
    let machine_id = row.machine_id;
    let pack_id = row.pack_id;
    let os: OsFamily = dec(&row.machine_os)?;
    let manifest = row.manifest_json.0;
    let overrides = row.profile_os_overrides_json.map(|o| o.0);
    let (mode, step_texts) = effective_mode_and_steps(&manifest, overrides.as_ref(), os);

    let steps = if mode == PackMode::Guided && !step_texts.is_empty() {
        let done_rows: Vec<StepRow> = sqlx::query_as(
            "SELECT s.step_index, u.login AS done_by_login, s.done_at
             FROM machine_pack_steps s
             JOIN users u ON u.id = s.done_by
             WHERE s.machine_id = $1 AND s.pack_id = $2",
        )
        .bind(machine_id)
        .bind(pack_id)
        .fetch_all(db)
        .await
        .db()?;
        let mut by_idx: HashMap<i32, (String, OffsetDateTime)> = HashMap::new();
        for sr in done_rows {
            by_idx.insert(sr.step_index, (sr.done_by_login, sr.done_at));
        }
        step_texts
            .into_iter()
            .enumerate()
            .map(|(i, text)| {
                let done_info = by_idx.get(&(i as i32));
                PackGuidedStepState {
                    index: i as u32,
                    text,
                    done: done_info.is_some(),
                    done_by: done_info.map(|(by, _)| by.clone()),
                    done_at: done_info.map(|(_, at)| *at),
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    let logs = match (row.logs_job_id, row.logs_collected_at, row.logs_size_bytes) {
        (Some(job_id), Some(collected_at), Some(bytes)) => Some(PackLogsInfo {
            job_id,
            size_bytes: bytes.max(0) as u64,
            collected_at,
            download_url: format!("/api/machines/{machine_id}/packs/{pack_id}/logs/{job_id}"),
        }),
        _ => None,
    };

    Ok(MachinePackDetail {
        machine_id,
        pack_id,
        pack_slug: row.pack_slug,
        pack_name: row.pack_name,
        profile_id: row.profile_id,
        profile_name: row.profile_name,
        os,
        mode,
        state: dec(&row.state)?,
        healthy: row.healthy,
        deferred_start: row.deferred_start,
        version: row.version,
        summary: row.summary,
        health: row.health_json.map(|h| h.0),
        options: row.options_json.0,
        steps,
        installed_at: row.installed_at,
        checked_at: row.checked_at,
        logs,
        in_clean_snapshot: clean_ids.contains(&pack_id),
        updated_at: row.updated_at,
    })
}

pub async fn list_machine_packs(db: &Db, machine_id: Uuid) -> LabResult<Vec<MachinePackDetail>> {
    let rows: Vec<MachinePackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{MACHINE_PACK_SELECT} WHERE mp.machine_id = $1 ORDER BY LOWER(p.name)"
    )))
    .bind(machine_id)
    .fetch_all(db)
    .await
    .db()?;
    let clean_ids = clean_snapshot_pack_ids(db, machine_id).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(hydrate_machine_pack_detail(db, row, &clean_ids).await?);
    }
    Ok(out)
}

pub async fn get_machine_pack(
    db: &Db,
    machine_id: Uuid,
    pack_id: Uuid,
) -> LabResult<Option<MachinePackDetail>> {
    let row: Option<MachinePackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{MACHINE_PACK_SELECT} WHERE mp.machine_id = $1 AND mp.pack_id = $2"
    )))
    .bind(machine_id)
    .bind(pack_id)
    .fetch_optional(db)
    .await
    .db()?;
    let Some(row) = row else {
        return Ok(None);
    };
    let clean_ids = clean_snapshot_pack_ids(db, machine_id).await?;
    Ok(Some(
        hydrate_machine_pack_detail(db, row, &clean_ids).await?,
    ))
}

#[derive(FromRow)]
struct MachinePackSummaryRow {
    machine_id: Uuid,
    pack_id: Uuid,
    pack_slug: String,
    pack_name: String,
    profile_id: Option<Uuid>,
    profile_name: Option<String>,
    state: String,
    healthy: bool,
    deferred_start: bool,
    version: Option<String>,
    summary: Option<String>,
    checked_at: Option<OffsetDateTime>,
}

impl TryFrom<MachinePackSummaryRow> for (Uuid, MachinePackSummary) {
    type Error = LabError;
    fn try_from(r: MachinePackSummaryRow) -> LabResult<Self> {
        Ok((
            r.machine_id,
            MachinePackSummary {
                pack_id: r.pack_id,
                pack_slug: r.pack_slug,
                pack_name: r.pack_name,
                profile_id: r.profile_id,
                profile_name: r.profile_name,
                state: dec(&r.state)?,
                healthy: r.healthy,
                deferred_start: r.deferred_start,
                version: r.version,
                summary: r.summary,
                checked_at: r.checked_at,
            },
        ))
    }
}

const MACHINE_PACK_SUMMARY_SELECT: &str = "SELECT mp.machine_id, mp.pack_id, p.slug AS pack_slug,
    p.name AS pack_name, mp.profile_id, pp.name AS profile_name,
    mp.state, mp.healthy, mp.deferred_start, mp.version, mp.summary, mp.checked_at
    FROM machine_packs mp
    JOIN software_packs p ON p.id = mp.pack_id
    LEFT JOIN pack_profiles pp ON pp.id = mp.profile_id";

pub async fn list_machine_pack_summaries(
    db: &Db,
    machine_id: Uuid,
) -> LabResult<Vec<MachinePackSummary>> {
    let rows: Vec<MachinePackSummaryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{MACHINE_PACK_SUMMARY_SELECT} WHERE mp.machine_id = $1 ORDER BY LOWER(p.name)"
    )))
    .bind(machine_id)
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(|r| Ok(<(Uuid, MachinePackSummary)>::try_from(r)?.1))
        .collect()
}

pub async fn list_all_machine_pack_summaries(
    db: &Db,
) -> LabResult<HashMap<Uuid, Vec<MachinePackSummary>>> {
    let rows: Vec<MachinePackSummaryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{MACHINE_PACK_SUMMARY_SELECT} ORDER BY LOWER(p.name)"
    )))
    .fetch_all(db)
    .await
    .db()?;
    let mut map: HashMap<Uuid, Vec<MachinePackSummary>> = HashMap::new();
    for r in rows {
        let (mid, summary) = <(Uuid, MachinePackSummary)>::try_from(r)?;
        map.entry(mid).or_default().push(summary);
    }
    Ok(map)
}

#[derive(Debug, Clone)]
pub struct UpsertMachinePack {
    pub machine_id: Uuid,
    pub pack_id: Uuid,
    pub profile_id: Option<Uuid>,
    pub state: HealthState,
    pub healthy: bool,
    pub deferred_start: bool,
    pub version: Option<String>,
    pub summary: Option<String>,
    pub health: Option<StructuredHealthResult>,
    pub options: BTreeMap<String, serde_json::Value>,
    pub installed_at: Option<OffsetDateTime>,
    pub checked_at: Option<OffsetDateTime>,
}

pub async fn upsert_machine_pack(db: &Db, row: &UpsertMachinePack) -> LabResult<()> {
    let ts = now();
    sqlx::query(
        "INSERT INTO machine_packs (
             machine_id, pack_id, profile_id, state, healthy, deferred_start,
             version, summary, health_json, options_json, installed_at, checked_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (machine_id, pack_id)
         DO UPDATE SET
             profile_id = EXCLUDED.profile_id,
             state = EXCLUDED.state,
             healthy = EXCLUDED.healthy,
             deferred_start = EXCLUDED.deferred_start,
             version = EXCLUDED.version,
             summary = EXCLUDED.summary,
             health_json = EXCLUDED.health_json,
             options_json = EXCLUDED.options_json,
             installed_at = COALESCE(EXCLUDED.installed_at, machine_packs.installed_at),
             checked_at = COALESCE(EXCLUDED.checked_at, machine_packs.checked_at),
             updated_at = EXCLUDED.updated_at",
    )
    .bind(row.machine_id)
    .bind(row.pack_id)
    .bind(row.profile_id)
    .bind(enc(&row.state)?)
    .bind(row.healthy)
    .bind(row.deferred_start)
    .bind(&row.version)
    .bind(&row.summary)
    .bind(row.health.as_ref().map(Json))
    .bind(Json(&row.options))
    .bind(row.installed_at)
    .bind(row.checked_at)
    .bind(ts)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

pub async fn set_machine_pack_logs(
    db: &Db,
    machine_id: Uuid,
    pack_id: Uuid,
    job_id: Uuid,
    size_bytes: u64,
) -> LabResult<Option<Uuid>> {
    let old: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT logs_job_id FROM machine_packs WHERE machine_id = $1 AND pack_id = $2",
    )
    .bind(machine_id)
    .bind(pack_id)
    .fetch_optional(db)
    .await
    .db()?;
    let ts = now();
    sqlx::query(
        "INSERT INTO machine_packs (machine_id, pack_id, logs_job_id, logs_collected_at, logs_size_bytes, updated_at)
         VALUES ($1, $2, $3, $4, $5, $4)
         ON CONFLICT (machine_id, pack_id)
         DO UPDATE SET logs_job_id = EXCLUDED.logs_job_id,
                       logs_collected_at = EXCLUDED.logs_collected_at,
                       logs_size_bytes = EXCLUDED.logs_size_bytes,
                       updated_at = EXCLUDED.updated_at",
    )
    .bind(machine_id)
    .bind(pack_id)
    .bind(job_id)
    .bind(ts)
    .bind(size_bytes as i64)
    .execute(db)
    .await
    .db()?;
    Ok(old.flatten())
}

pub async fn clear_deferred_start_for_machine(db: &Db, machine_id: Uuid) -> LabResult<u64> {
    let ts = now();
    let r = sqlx::query(
        "UPDATE machine_packs SET deferred_start = FALSE, updated_at = $2
         WHERE machine_id = $1 AND deferred_start = TRUE",
    )
    .bind(machine_id)
    .bind(ts)
    .execute(db)
    .await
    .db()?;
    Ok(r.rows_affected())
}

/// On controller startup, mark any orphaned `installing` rows as `failed` while preserving
/// `before-<pack_slug>` safety snapshots (§9.3).
pub async fn fail_interrupted_pack_installs(db: &Db) -> LabResult<u64> {
    let ts = now();
    let r = sqlx::query(
        "UPDATE machine_packs
         SET state = 'failed', healthy = FALSE,
             summary = 'Interrupted by a labd restart. Revert to before-<pack> or retry.',
             updated_at = $1
         WHERE state = 'installing'",
    )
    .bind(ts)
    .execute(db)
    .await
    .db()?;
    Ok(r.rows_affected())
}

pub async fn set_guided_step(
    db: &Db,
    machine_id: Uuid,
    pack_id: Uuid,
    step_index: u32,
    done_by_user_id: Uuid,
    done: bool,
) -> LabResult<()> {
    if done {
        let ts = now();
        sqlx::query(
            "INSERT INTO machine_pack_steps (machine_id, pack_id, step_index, done_by, done_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (machine_id, pack_id, step_index)
             DO UPDATE SET done_by = EXCLUDED.done_by, done_at = EXCLUDED.done_at",
        )
        .bind(machine_id)
        .bind(pack_id)
        .bind(step_index as i32)
        .bind(done_by_user_id)
        .bind(ts)
        .execute(db)
        .await
        .db()?;
    } else {
        sqlx::query(
            "DELETE FROM machine_pack_steps
             WHERE machine_id = $1 AND pack_id = $2 AND step_index = $3",
        )
        .bind(machine_id)
        .bind(pack_id)
        .bind(step_index as i32)
        .execute(db)
        .await
        .db()?;
    }
    Ok(())
}

pub async fn clear_guided_steps(db: &Db, machine_id: Uuid, pack_id: Uuid) -> LabResult<()> {
    sqlx::query("DELETE FROM machine_pack_steps WHERE machine_id = $1 AND pack_id = $2")
        .bind(machine_id)
        .bind(pack_id)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn count_guided_steps_done(db: &Db, machine_id: Uuid, pack_id: Uuid) -> LabResult<usize> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM machine_pack_steps WHERE machine_id = $1 AND pack_id = $2",
    )
    .bind(machine_id)
    .bind(pack_id)
    .fetch_one(db)
    .await
    .db()?;
    Ok(n.max(0) as usize)
}
