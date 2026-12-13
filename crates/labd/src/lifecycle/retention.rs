//! Automatic data retention and orphan artifact garbage collection.
//!
//! Settings live in PostgreSQL's `settings` table under the `retention.*` namespace (internal
//! controller settings, not reachable via `/api/settings`). Every day-count retention knob uses
//! `0` to mean "disabled / keep forever" and caps at [`MAX_RETENTION_DAYS`] (10 years).
//!
//! [`prune_retention`] is safe to call both from the periodic lifecycle sweep and on demand from
//! `POST /api/host/retention/run`:
//!
//! * Finished `jobs` (`succeeded`, `failed`, `cancelled`) older than `job_retention_days` are
//!   pruned along with their `job_log` lines, skipping any job still referenced by
//!   `active_build_vms`, `upload_sessions`, or pending `images`.
//! * Completed `console_recordings` (`ended_at IS NOT NULL`) older than `recording_retention_days`
//!   are pruned together with their `.guac` and `.jsonl` files strictly inside `recordings_dir`;
//!   active recordings are never touched.
//! * `cua_trajectory_events` older than `trajectory_retention_days` (excluding events belonging to
//!   in-progress recordings) and their empty finished `.jsonl` sidecar files are pruned.
//! * Resolved `hitl_approvals` (`status != 'pending'`) older than `hitl_retention_days` are pruned.
//! * `webhook_deliveries` older than [`WEBHOOK_DELIVERY_RETENTION_DAYS`] (30 days) are pruned.
//! * When `orphan_gc_enabled` is `true`, unreferenced pack artifact blobs and stale `LocalFS`
//!   `.staging/` files older than [`ORPHAN_BLOB_GRACE_HOURS`] (24 hours) are removed without ever
//!   touching digests or paths referenced by `images`, `pack_artifacts`, `pack_profiles`, or active
//!   `upload_sessions`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use lab_core::{LabError, LabResult, RetentionSettings, StorageKind, UpdateRetentionRequest};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::api::recordings::{recording_file_path, trajectory_file_path};
use crate::artifacts::LocalFsArtifactStore;
use crate::db::{self, Db, DbExt};
use crate::state::AppState;

/// Settings-table key for finished job retention in days (`0` = keep forever).
pub const JOB_DAYS_KEY: &str = "retention.job_days";
/// Settings-table key for console recording retention in days (`0` = keep forever).
pub const RECORDING_DAYS_KEY: &str = "retention.recording_days";
/// Settings-table key for CUA trajectory retention in days (`0` = keep forever).
pub const TRAJECTORY_DAYS_KEY: &str = "retention.trajectory_days";
/// Settings-table key for resolved HITL approval retention in days (`0` = keep forever).
pub const HITL_DAYS_KEY: &str = "retention.hitl_days";
/// Settings-table key enabling periodic orphan artifact garbage collection.
pub const ORPHAN_GC_ENABLED_KEY: &str = "retention.orphan_gc_enabled";

/// Maximum configurable retention period in days (10 years). `0` disables pruning.
pub const MAX_RETENTION_DAYS: u32 = 3650;
/// Fixed retention period for outbound `webhook_deliveries` history, in days.
pub const WEBHOOK_DELIVERY_RETENTION_DAYS: u32 = 30;
/// Minimum age in hours before an unreferenced pack blob or staging file is eligible for GC.
pub const ORPHAN_BLOB_GRACE_HOURS: i64 = 24;

/// Summary of rows and files pruned during one [`prune_retention`] pass.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RetentionReport {
    /// Finished `jobs` rows deleted (along with paired `job_log` rows).
    pub jobs_pruned: u64,
    /// Completed `console_recordings` rows (and paired `.guac`/`.jsonl` files) deleted.
    pub recordings_pruned: u64,
    /// `cua_trajectory_events` rows deleted.
    pub trajectories_pruned: u64,
    /// Resolved `hitl_approvals` rows deleted.
    pub hitl_pruned: u64,
    /// `webhook_deliveries` rows older than 30 days deleted.
    pub webhook_deliveries_pruned: u64,
    /// Unreferenced pack blobs and stale `LocalFS` staging files deleted.
    pub orphan_blobs_pruned: u64,
}

impl RetentionReport {
    /// Returns `true` when nothing was pruned in this pass.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.jobs_pruned == 0
            && self.recordings_pruned == 0
            && self.trajectories_pruned == 0
            && self.hitl_pruned == 0
            && self.webhook_deliveries_pruned == 0
            && self.orphan_blobs_pruned == 0
    }
}

/// Validate a retention day count (`0` = disabled, maximum [`MAX_RETENTION_DAYS`]).
pub fn validate_retention_days(field: &str, days: u32) -> LabResult<()> {
    if days > MAX_RETENTION_DAYS {
        return Err(LabError::invalid(
            format!("{field} must be at most {MAX_RETENTION_DAYS} days (10 years)"),
            Some("Enter 0 to keep records indefinitely, or a number of days from 1 to 3650."),
        )
        .on_field(field));
    }
    Ok(())
}

/// Validate every populated day-count field on an [`UpdateRetentionRequest`].
pub fn validate_update_request(req: &UpdateRetentionRequest) -> LabResult<()> {
    if let Some(d) = req.job_retention_days {
        validate_retention_days("job_retention_days", d)?;
    }
    if let Some(d) = req.recording_retention_days {
        validate_retention_days("recording_retention_days", d)?;
    }
    if let Some(d) = req.trajectory_retention_days {
        validate_retention_days("trajectory_retention_days", d)?;
    }
    if let Some(d) = req.hitl_retention_days {
        validate_retention_days("hitl_retention_days", d)?;
    }
    Ok(())
}

/// Compute the UTC pruning cutoff for `days` relative to `now`, or `None` when disabled (`0`).
#[must_use]
pub fn cutoff_for_days(now: OffsetDateTime, days: u32) -> Option<OffsetDateTime> {
    if days == 0 {
        None
    } else {
        Some(now - time::Duration::days(i64::from(days)))
    }
}

/// Compute the UTC cutoff for orphan blob garbage collection (`now - 24h`).
#[must_use]
pub fn orphan_gc_cutoff(now: OffsetDateTime) -> OffsetDateTime {
    now - time::Duration::hours(ORPHAN_BLOB_GRACE_HOURS)
}

/// Merge an [`UpdateRetentionRequest`] onto existing [`RetentionSettings`] after validation.
pub fn apply_update(
    current: &RetentionSettings,
    req: &UpdateRetentionRequest,
) -> LabResult<RetentionSettings> {
    validate_update_request(req)?;
    Ok(RetentionSettings {
        job_retention_days: req.job_retention_days.unwrap_or(current.job_retention_days),
        recording_retention_days: req
            .recording_retention_days
            .unwrap_or(current.recording_retention_days),
        trajectory_retention_days: req
            .trajectory_retention_days
            .unwrap_or(current.trajectory_retention_days),
        hitl_retention_days: req
            .hitl_retention_days
            .unwrap_or(current.hitl_retention_days),
        orphan_gc_enabled: req.orphan_gc_enabled.unwrap_or(current.orphan_gc_enabled),
    })
}

/// Load effective [`RetentionSettings`] from PostgreSQL `settings`, falling back to defaults.
pub async fn load_retention_settings(db: &Db) -> LabResult<RetentionSettings> {
    let defaults = RetentionSettings::default();
    Ok(RetentionSettings {
        job_retention_days: db::get_setting::<u32>(db, JOB_DAYS_KEY)
            .await?
            .unwrap_or(defaults.job_retention_days),
        recording_retention_days: db::get_setting::<u32>(db, RECORDING_DAYS_KEY)
            .await?
            .unwrap_or(defaults.recording_retention_days),
        trajectory_retention_days: db::get_setting::<u32>(db, TRAJECTORY_DAYS_KEY)
            .await?
            .unwrap_or(defaults.trajectory_retention_days),
        hitl_retention_days: db::get_setting::<u32>(db, HITL_DAYS_KEY)
            .await?
            .unwrap_or(defaults.hitl_retention_days),
        orphan_gc_enabled: db::get_setting::<bool>(db, ORPHAN_GC_ENABLED_KEY)
            .await?
            .unwrap_or(defaults.orphan_gc_enabled),
    })
}

/// Validate and persist updated [`RetentionSettings`] to PostgreSQL `settings`, recording `by`.
pub async fn save_retention_settings(
    db: &Db,
    req: &UpdateRetentionRequest,
    by: &str,
) -> LabResult<RetentionSettings> {
    let before = load_retention_settings(db).await?;
    let after = apply_update(&before, req)?;
    if after.job_retention_days != before.job_retention_days {
        db::set_setting_by(db, JOB_DAYS_KEY, &after.job_retention_days, by).await?;
    }
    if after.recording_retention_days != before.recording_retention_days {
        db::set_setting_by(db, RECORDING_DAYS_KEY, &after.recording_retention_days, by).await?;
    }
    if after.trajectory_retention_days != before.trajectory_retention_days {
        db::set_setting_by(
            db,
            TRAJECTORY_DAYS_KEY,
            &after.trajectory_retention_days,
            by,
        )
        .await?;
    }
    if after.hitl_retention_days != before.hitl_retention_days {
        db::set_setting_by(db, HITL_DAYS_KEY, &after.hitl_retention_days, by).await?;
    }
    if after.orphan_gc_enabled != before.orphan_gc_enabled {
        db::set_setting_by(db, ORPHAN_GC_ENABLED_KEY, &after.orphan_gc_enabled, by).await?;
    }
    Ok(after)
}

/// Execute one complete retention pruning and optional orphan GC pass as of `now`.
pub async fn prune_retention(st: &AppState, now: OffsetDateTime) -> LabResult<RetentionReport> {
    let settings = load_retention_settings(&st.db).await?;
    let mut report = RetentionReport::default();

    if let Some(cutoff) = cutoff_for_days(now, settings.job_retention_days) {
        report.jobs_pruned = prune_jobs(&st.db, cutoff).await?;
    }

    if let Some(cutoff) = cutoff_for_days(now, settings.recording_retention_days) {
        report.recordings_pruned = prune_recordings(st, cutoff).await?;
    }

    if let Some(cutoff) = cutoff_for_days(now, settings.trajectory_retention_days) {
        report.trajectories_pruned = prune_trajectories(st, cutoff).await?;
    }

    if let Some(cutoff) = cutoff_for_days(now, settings.hitl_retention_days) {
        report.hitl_pruned = prune_hitl_approvals(&st.db, cutoff).await?;
    }

    if let Some(cutoff) = cutoff_for_days(now, WEBHOOK_DELIVERY_RETENTION_DAYS) {
        report.webhook_deliveries_pruned = prune_webhook_deliveries(&st.db, cutoff).await?;
    }

    if settings.orphan_gc_enabled {
        report.orphan_blobs_pruned = prune_orphan_blobs(st, orphan_gc_cutoff(now)).await?;
    }

    Ok(report)
}

/// Delete finished `jobs` older than `cutoff` (and their `job_log` rows), preserving any job still
/// referenced by `active_build_vms`, `upload_sessions`, or pending `images`.
async fn prune_jobs(db: &Db, cutoff: OffsetDateTime) -> LabResult<u64> {
    let count: i64 = sqlx::query_scalar(
        "WITH pruned AS (
             DELETE FROM jobs j
             WHERE j.state IN ('succeeded', 'failed', 'cancelled')
               AND j.updated_at < $1
               AND NOT EXISTS (SELECT 1 FROM active_build_vms b WHERE b.job_id = j.id)
               AND NOT EXISTS (SELECT 1 FROM upload_sessions u WHERE u.job_id = j.id)
               AND NOT EXISTS (
                   SELECT 1 FROM images i WHERE i.job_id = j.id AND i.state = 'pending'
               )
             RETURNING j.id
         ),
         pruned_logs AS (
             DELETE FROM job_log l
             WHERE l.job_id IN (SELECT id FROM pruned)
         )
         SELECT COUNT(*) FROM pruned",
    )
    .bind(cutoff)
    .fetch_one(db)
    .await
    .db()?;
    Ok(u64::try_from(count).unwrap_or(0))
}

/// Delete finished `console_recordings` older than `cutoff` and remove their `.guac` and `.jsonl`
/// files strictly inside `recordings_dir`. Active recordings are never deleted.
async fn prune_recordings(st: &AppState, cutoff: OffsetDateTime) -> LabResult<u64> {
    let candidates: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, file_path
         FROM console_recordings
         WHERE ended_at IS NOT NULL
           AND ended_at < $1",
    )
    .bind(cutoff)
    .fetch_all(&st.db)
    .await
    .db()?;

    let recordings_dir = st.config.recordings_dir();
    let mut pruned = 0u64;

    for (rec_id, stored_path) in candidates {
        if st.active_consoles.is_recording_active(rec_id) {
            continue;
        }
        let res = sqlx::query(
            "DELETE FROM console_recordings
             WHERE id = $1
               AND ended_at IS NOT NULL",
        )
        .bind(rec_id)
        .execute(&st.db)
        .await
        .db()?;
        if res.rows_affected() == 0 {
            continue;
        }

        let canonical_guac = recording_file_path(st, rec_id);
        if canonical_guac.parent() == Some(recordings_dir.as_path()) {
            remove_file_if_present(&canonical_guac).await;
        }
        let canonical_jsonl = trajectory_file_path(st, rec_id);
        if canonical_jsonl.parent() == Some(recordings_dir.as_path()) {
            remove_file_if_present(&canonical_jsonl).await;
        }
        let raw_path = PathBuf::from(&stored_path);
        if raw_path != canonical_guac && raw_path.parent() == Some(recordings_dir.as_path()) {
            remove_file_if_present(&raw_path).await;
        }
        pruned += 1;
    }

    Ok(pruned)
}

/// Delete `cua_trajectory_events` older than `cutoff` (excluding events tied to in-progress
/// recordings) and remove paired `.jsonl` sidecar files whose events have all been pruned.
async fn prune_trajectories(st: &AppState, cutoff: OffsetDateTime) -> LabResult<u64> {
    let res = sqlx::query(
        "DELETE FROM cua_trajectory_events
         WHERE created_at < $1
           AND (
               recording_id IS NULL
               OR NOT EXISTS (
                   SELECT 1 FROM console_recordings r
                   WHERE r.id = cua_trajectory_events.recording_id
                     AND r.ended_at IS NULL
               )
           )",
    )
    .bind(cutoff)
    .execute(&st.db)
    .await
    .db()?;
    let pruned = res.rows_affected();

    let empty_finished_recordings: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT r.id
         FROM console_recordings r
         WHERE r.ended_at IS NOT NULL
           AND r.ended_at < $1
           AND NOT EXISTS (
               SELECT 1 FROM cua_trajectory_events e WHERE e.recording_id = r.id
           )",
    )
    .bind(cutoff)
    .fetch_all(&st.db)
    .await
    .db()?;

    let recordings_dir = st.config.recordings_dir();
    for (rec_id,) in empty_finished_recordings {
        if st.active_consoles.is_recording_active(rec_id) {
            continue;
        }
        let sidecar = trajectory_file_path(st, rec_id);
        if sidecar.parent() == Some(recordings_dir.as_path()) {
            remove_file_if_present(&sidecar).await;
        }
    }

    Ok(pruned)
}

/// Delete resolved `hitl_approvals` (`status != 'pending'`) older than `cutoff`.
async fn prune_hitl_approvals(db: &Db, cutoff: OffsetDateTime) -> LabResult<u64> {
    let res = sqlx::query(
        "DELETE FROM hitl_approvals
         WHERE status != 'pending'
           AND COALESCE(resolved_at, created_at) < $1",
    )
    .bind(cutoff)
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected())
}

/// Delete `webhook_deliveries` rows older than `cutoff`.
async fn prune_webhook_deliveries(db: &Db, cutoff: OffsetDateTime) -> LabResult<u64> {
    let res = sqlx::query("DELETE FROM webhook_deliveries WHERE created_at < $1")
        .bind(cutoff)
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected())
}

/// Safely delete unreferenced pack artifact blobs and stale `LocalFS` `.staging/` files older than
/// `cutoff`, never touching anything referenced in `images`, `pack_artifacts`, `pack_profiles`, or
/// active `upload_sessions`.
async fn prune_orphan_blobs(st: &AppState, cutoff: OffsetDateTime) -> LabResult<u64> {
    let mut referenced_sha256s: HashSet<String> = HashSet::new();
    let mut protected_paths: HashSet<PathBuf> = HashSet::new();

    // 1. All digests referenced by software packs and pack profiles (`pack_artifacts` covers both
    //    default pack artifacts and profile-scoped override artifacts).
    let pack_shas: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT LOWER(sha256) FROM pack_artifacts WHERE sha256 IS NOT NULL",
    )
    .fetch_all(&st.db)
    .await
    .db()?;
    for (sha,) in pack_shas {
        referenced_sha256s.insert(sha);
    }

    // 2. All image digests and file paths referenced in `images`.
    let image_refs: Vec<(Option<String>, String)> =
        sqlx::query_as("SELECT LOWER(sha256), path FROM images")
            .fetch_all(&st.db)
            .await
            .db()?;
    for (sha, path) in image_refs {
        if let Some(s) = sha {
            referenced_sha256s.insert(s);
        }
        if !path.is_empty() {
            record_protected_path(&mut protected_paths, PathBuf::from(path)).await;
        }
    }

    // 3. All active resumable `upload_sessions` (digests, staging paths, and object keys).
    let upload_refs: Vec<(Option<String>, Option<String>, String)> = sqlx::query_as(
        "SELECT LOWER(expected_sha256), staging_path, object_key FROM upload_sessions",
    )
    .fetch_all(&st.db)
    .await
    .db()?;
    for (sha, staging, object_key) in upload_refs {
        if let Some(s) = sha {
            referenced_sha256s.insert(s);
        }
        if let Some(hex) = extract_sha256_from_key(&object_key) {
            referenced_sha256s.insert(hex);
        }
        if let Some(p) = staging
            && !p.is_empty()
        {
            record_protected_path(&mut protected_paths, PathBuf::from(p)).await;
        }
    }

    let mut pruned = 0u64;

    // Sweep unreferenced content-addressed pack blobs under `<data_dir>/packs/artifacts/sha256/`.
    if st.storage.status(StorageKind::Data).usable.is_ok() {
        let pack_sha_dir = crate::packs::packs_root(&st.config.data_dir)
            .join("artifacts")
            .join("sha256");
        pruned +=
            sweep_orphan_pack_blobs(&pack_sha_dir, &referenced_sha256s, &protected_paths, cutoff)
                .await;
    }

    // Sweep stale unreferenced files inside LocalFS `.staging/` directories.
    let local_view = LocalFsArtifactStore::new(st.config.data_dir.clone(), st.storage.clone());
    for (kind, staging_dir) in local_view.all_staging_dirs() {
        if st.storage.status(kind).usable.is_err() {
            continue;
        }
        pruned += sweep_orphan_staging_dir(&staging_dir, &protected_paths, cutoff).await;
    }

    Ok(pruned)
}

async fn record_protected_path(set: &mut HashSet<PathBuf>, path: PathBuf) {
    if let Ok(canon) = tokio::fs::canonicalize(&path).await {
        set.insert(canon);
    }
    set.insert(path);
}

fn extract_sha256_from_key(key: &str) -> Option<String> {
    let segment = key.rsplit('/').next()?;
    let stem = segment.split('.').next().unwrap_or(segment);
    if stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(stem.to_ascii_lowercase())
    } else {
        None
    }
}

fn is_older_than(modified: SystemTime, cutoff: OffsetDateTime) -> bool {
    OffsetDateTime::from(modified) < cutoff
}

async fn sweep_orphan_pack_blobs(
    dir: &Path,
    referenced_sha256s: &HashSet<String>,
    protected_paths: &HashSet<PathBuf>,
    cutoff: OffsetDateTime,
) -> u64 {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return 0;
    };
    let mut pruned = 0u64;
    while let Ok(Some(entry)) = rd.next_entry().await {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        if name.starts_with('.') || referenced_sha256s.contains(&name) {
            continue;
        }
        if is_path_protected(&path, protected_paths).await {
            continue;
        }
        if remove_if_stale_regular_file(&path, cutoff).await {
            pruned += 1;
        }
    }
    pruned
}

async fn sweep_orphan_staging_dir(
    dir: &Path,
    protected_paths: &HashSet<PathBuf>,
    cutoff: OffsetDateTime,
) -> u64 {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return 0;
    };
    let mut pruned = 0u64;
    while let Ok(Some(entry)) = rd.next_entry().await {
        let path = entry.path();
        if is_path_protected(&path, protected_paths).await {
            continue;
        }
        if remove_if_stale_regular_file(&path, cutoff).await {
            pruned += 1;
        }
    }
    pruned
}

async fn is_path_protected(path: &Path, protected_paths: &HashSet<PathBuf>) -> bool {
    if protected_paths.contains(path) {
        return true;
    }
    if let Ok(canon) = tokio::fs::canonicalize(path).await
        && protected_paths.contains(&canon)
    {
        return true;
    }
    false
}

async fn remove_if_stale_regular_file(path: &Path, cutoff: OffsetDateTime) -> bool {
    let Ok(meta) = tokio::fs::symlink_metadata(path).await else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let Ok(modified) = meta.modified() else {
        return false;
    };
    if !is_older_than(modified, cutoff) {
        return false;
    }
    match tokio::fs::remove_file(path).await {
        Ok(()) => {
            tracing::info!(path = %path.display(), "retention GC removed orphan artifact blob");
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "retention GC couldn't remove orphan blob");
            false
        }
    }
}

async fn remove_file_if_present(path: &Path) {
    if let Err(e) = tokio::fs::remove_file(path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), error = %e, "retention couldn't remove file");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_retention_days_accepts_zero_through_max_and_rejects_above() {
        assert!(validate_retention_days("job_retention_days", 0).is_ok());
        assert!(validate_retention_days("job_retention_days", 1).is_ok());
        assert!(validate_retention_days("job_retention_days", 90).is_ok());
        assert!(validate_retention_days("job_retention_days", MAX_RETENTION_DAYS).is_ok());

        let err = validate_retention_days("job_retention_days", MAX_RETENTION_DAYS + 1)
            .expect_err("days above MAX_RETENTION_DAYS must be rejected");
        assert!(matches!(err, LabError::Invalid { .. }));
        assert_eq!(err.field(), Some("job_retention_days"));
    }

    #[test]
    fn apply_update_preserves_omitted_fields_and_validates_bounds() {
        let base = RetentionSettings::default();
        let updated = apply_update(
            &base,
            &UpdateRetentionRequest {
                job_retention_days: Some(0),
                recording_retention_days: Some(14),
                trajectory_retention_days: None,
                hitl_retention_days: Some(365),
                orphan_gc_enabled: Some(false),
            },
        )
        .unwrap();
        assert_eq!(updated.job_retention_days, 0);
        assert_eq!(updated.recording_retention_days, 14);
        assert_eq!(
            updated.trajectory_retention_days,
            base.trajectory_retention_days
        );
        assert_eq!(updated.hitl_retention_days, 365);
        assert!(!updated.orphan_gc_enabled);

        let err = apply_update(
            &base,
            &UpdateRetentionRequest {
                hitl_retention_days: Some(MAX_RETENTION_DAYS + 10),
                ..UpdateRetentionRequest::default()
            },
        )
        .expect_err("out-of-range hitl_retention_days must fail");
        assert_eq!(err.field(), Some("hitl_retention_days"));
    }

    #[test]
    fn cutoff_math_disables_at_zero_and_subtracts_exact_days() {
        let now = OffsetDateTime::from_unix_timestamp(1_781_524_800).unwrap();
        assert_eq!(cutoff_for_days(now, 0), None);
        assert_eq!(cutoff_for_days(now, 1), Some(now - time::Duration::days(1)));
        assert_eq!(
            cutoff_for_days(now, 30),
            Some(now - time::Duration::days(30))
        );
        assert_eq!(orphan_gc_cutoff(now), now - time::Duration::hours(24));
    }

    #[test]
    fn extract_sha256_from_object_keys_handles_extensions_and_ignores_non_digests() {
        let hex = "a".repeat(64);
        assert_eq!(
            extract_sha256_from_key(&format!("packs/sha256/{hex}")),
            Some(hex)
        );
        assert_eq!(
            extract_sha256_from_key(&format!("goldens/sha256/{}.qcow2", "B".repeat(64))),
            Some("b".repeat(64))
        );
        assert_eq!(extract_sha256_from_key("archives/vm-1234.tar"), None);
        assert_eq!(extract_sha256_from_key(""), None);
    }

    #[test]
    fn retention_report_is_empty_reflects_all_counters() {
        let mut r = RetentionReport::default();
        assert!(r.is_empty());
        r.orphan_blobs_pruned = 1;
        assert!(!r.is_empty());
    }
}
