//! Scoped `UploadGrant` registry, pending upload metadata, startup orphan `.part` sweep, and
//! periodic `upload_sessions` TTL reaper (§6.4).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use lab_core::{LabError, LabResult, OsFamily, UploadPurpose};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{LocalFsArtifactStore, UPLOAD_REAPER_INTERVAL};
use crate::config::ArtifactBackend;
use crate::db::{self, UploadTargetKind};
use crate::state::AppState;

/// Scoped controller-side upload grant bound to `(grant_id, node_id, job_id, purpose, max_bytes)`.
#[derive(Debug, Clone)]
pub struct UploadGrantRecord {
    pub grant_id: Uuid,
    pub node_id: String,
    pub job_id: Option<Uuid>,
    pub purpose: UploadPurpose,
    pub target_kind: UploadTargetKind,
    pub max_bytes: u64,
    pub expires_at: OffsetDateTime,
    /// Optional fixed object key (e.g. `archives/<machine_id>-<stamp>.tar`).
    pub object_key_override: Option<String>,
    /// Single-session consumption flag: flipped to `true` when `validate_node_grant` accepts the
    /// grant so an active grant cannot be replayed to start additional upload sessions.
    pub consumed: bool,
}

/// Sidecar metadata attached to an active upload session until `complete` promotes it into
/// `images`, `pack_artifacts`, or notifies the awaiting `MakeImage`/archive job.
#[derive(Debug, Clone, Default)]
pub struct PendingUploadMeta {
    pub grant_id: Option<Uuid>,
    pub catalog_id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub pack_id: Option<Uuid>,
    pub profile_id: Option<Uuid>,
    pub os: Option<OsFamily>,
    pub file_name: Option<String>,
    pub required_node_labels: Vec<String>,
}

/// Summary of a finalized node upload (`FlattenAndUpload` / `ExportAndUpload`), stored briefly so
/// the controller job can read the promoted object key / local path after the RPC finishes.
#[derive(Debug, Clone)]
pub struct CompletedUploadInfo {
    pub upload_id: Uuid,
    pub grant_id: Option<Uuid>,
    pub purpose: UploadPurpose,
    pub object_key: String,
    pub local_path: Option<PathBuf>,
    pub sha256: String,
    pub size_bytes: u64,
}

/// In-memory coordination table for active `UploadGrant`s, pending admin upload metadata, and
/// recently finalized node uploads.
#[derive(Default)]
pub struct UploadManager {
    grants: RwLock<HashMap<Uuid, UploadGrantRecord>>,
    pending_meta: RwLock<HashMap<Uuid, PendingUploadMeta>>,
    completed: RwLock<HashMap<Uuid, CompletedUploadInfo>>,
    session_locks: RwLock<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
}

impl UploadManager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint a new scoped `UploadGrant` bound to `(node_id, job_id, purpose, max_bytes)` for
    /// `FlattenAndUpload` or `ExportAndUpload`.
    pub fn issue_node_grant(
        &self,
        node_id: impl Into<String>,
        job_id: Option<Uuid>,
        purpose: UploadPurpose,
        max_bytes: u64,
        ttl: time::Duration,
        object_key_override: Option<String>,
    ) -> lab_node::UploadGrant {
        let grant_id = Uuid::new_v4();
        let expires_at = db::now() + ttl;
        let target_kind = match purpose {
            UploadPurpose::Golden => UploadTargetKind::Data,
            UploadPurpose::Archive => UploadTargetKind::Archive,
            UploadPurpose::Iso => UploadTargetKind::Library,
            UploadPurpose::PackArtifact => UploadTargetKind::Packs,
        };
        let record = UploadGrantRecord {
            grant_id,
            node_id: node_id.into(),
            job_id,
            purpose,
            target_kind,
            max_bytes,
            expires_at,
            object_key_override,
            consumed: false,
        };
        crate::write_unpoison(&self.grants).insert(grant_id, record);
        lab_node::UploadGrant {
            grant_id: grant_id.to_string(),
            max_bytes,
            expires_at,
        }
    }

    /// Validate and atomically consume a single-use `UploadGrant`, ensuring `grant_id` exists,
    /// belongs to `node_id`, has not expired or been used already, matches `purpose`, has a
    /// non-zero `max_bytes`, and permits `0 < size_bytes <= max_bytes`.
    pub fn validate_node_grant(
        &self,
        grant_id: Uuid,
        node_id: &str,
        purpose: UploadPurpose,
        size_bytes: u64,
    ) -> LabResult<UploadGrantRecord> {
        let mut guard = crate::write_unpoison(&self.grants);
        let Some(rec) = guard.get_mut(&grant_id) else {
            return Err(LabError::forbidden(
                "Upload grant is missing, expired, or already revoked",
                None,
            ));
        };
        if rec.node_id != node_id {
            return Err(LabError::forbidden(
                "Upload grant does not belong to this compute node",
                None,
            ));
        }
        if db::now() >= rec.expires_at {
            return Err(LabError::forbidden("Upload grant has expired", None));
        }
        if rec.consumed {
            return Err(LabError::forbidden(
                "Upload grant has already been used",
                None,
            ));
        }
        if rec.purpose != purpose {
            return Err(LabError::invalid(
                "Upload purpose does not match the issued upload grant",
                None,
            ));
        }
        if rec.max_bytes == 0 {
            return Err(LabError::invalid(
                "Upload grant max_bytes must be greater than zero",
                None,
            ));
        }
        if size_bytes == 0 {
            return Err(LabError::invalid(
                "Artifact upload size_bytes must be greater than zero",
                None,
            ));
        }
        if size_bytes > rec.max_bytes {
            return Err(LabError::Capacity {
                message: format!(
                    "Artifact size ({size_bytes} bytes) exceeds upload grant limit ({} bytes)",
                    rec.max_bytes
                ),
                hint: None,
            });
        }
        rec.consumed = true;
        Ok(rec.clone())
    }

    /// Roll back a single-use grant consumption when session creation fails before an upload
    /// session is created (e.g. transient `5xx` from R2 or PostgreSQL), allowing the worker to
    /// safely retry `POST /api/node/artifacts/uploads`. No-op if the grant was already revoked.
    pub fn release_node_grant(&self, grant_id: Uuid) {
        if let Some(rec) = crate::write_unpoison(&self.grants).get_mut(&grant_id) {
            rec.consumed = false;
        }
    }

    /// Revoke an issued upload grant once the job finishes or fails.
    pub fn revoke_grant(&self, grant_id: Uuid) {
        crate::write_unpoison(&self.grants).remove(&grant_id);
    }

    /// Store sidecar metadata for a newly created upload session.
    pub fn set_pending_meta(&self, upload_id: Uuid, meta: PendingUploadMeta) {
        crate::write_unpoison(&self.pending_meta).insert(upload_id, meta);
    }

    /// Read sidecar metadata for an active upload session.
    #[must_use]
    pub fn get_pending_meta(&self, upload_id: Uuid) -> Option<PendingUploadMeta> {
        crate::read_unpoison(&self.pending_meta)
            .get(&upload_id)
            .cloned()
    }

    /// Remove and return sidecar metadata for an upload session.
    pub fn take_pending_meta(&self, upload_id: Uuid) -> Option<PendingUploadMeta> {
        crate::write_unpoison(&self.pending_meta).remove(&upload_id)
    }

    /// Record a completed node upload so the awaiting job can locate the promoted object.
    pub fn record_completed(&self, info: CompletedUploadInfo) {
        crate::write_unpoison(&self.completed).insert(info.upload_id, info);
    }

    /// Take a completed upload summary by `upload_id`.
    pub fn take_completed(&self, upload_id: Uuid) -> Option<CompletedUploadInfo> {
        crate::write_unpoison(&self.completed).remove(&upload_id)
    }

    /// Return the per-`upload_id` serialization mutex guarding chunk writes and finalization.
    #[must_use]
    pub fn session_lock(&self, upload_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        if let Some(lock) = crate::read_unpoison(&self.session_locks).get(&upload_id) {
            return lock.clone();
        }
        crate::write_unpoison(&self.session_locks)
            .entry(upload_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Drop the per-`upload_id` lock entry once an upload session has been finalized or reaped.
    pub fn remove_session_lock(&self, upload_id: Uuid) {
        crate::write_unpoison(&self.session_locks).remove(&upload_id);
    }

    /// Prune expired grants from memory.
    pub fn prune_expired_grants(&self, now_ts: OffsetDateTime) -> usize {
        let mut grants = crate::write_unpoison(&self.grants);
        let before = grants.len();
        grants.retain(|_, g| g.expires_at > now_ts);
        before.saturating_sub(grants.len())
    }
}

/// Counters reported by [`reap_expired_uploads`] and [`startup_sweep_and_restore_reservations`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReapReport {
    pub expired_sessions: usize,
    pub aborted_r2_uploads: usize,
    pub unlinked_staging_files: usize,
    pub restored_reservations: usize,
}

/// Delete expired `upload_sessions`, abort expired R2 multipart uploads, unlink expired `LocalFS`
/// `.staging/*.part` files, and release their byte reservations (§6.4).
pub async fn reap_expired_uploads(st: &AppState) -> LabResult<ReapReport> {
    let now_ts = db::now();
    let expired = db::list_expired_upload_sessions(&st.db, now_ts).await?;
    let mut report = ReapReport::default();

    for rec in expired {
        report.expired_sessions += 1;
        match rec.storage_backend {
            ArtifactBackend::R2 => {
                if let Some(r2_id) = rec.r2_upload_id.as_deref() {
                    match st.artifacts.abort_multipart(&rec.object_key, r2_id).await {
                        Ok(()) => {
                            report.aborted_r2_uploads += 1;
                        }
                        Err(e) => {
                            tracing::warn!(
                                upload_id = %rec.id,
                                key = %rec.object_key,
                                error = %e,
                                "failed to abort expired R2 multipart upload"
                            );
                        }
                    }
                }
            }
            ArtifactBackend::LocalFs => {
                if let Some(path) = rec.staging_path.as_deref() {
                    match tokio::fs::remove_file(path).await {
                        Ok(()) => {
                            report.unlinked_staging_files += 1;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            tracing::warn!(
                                upload_id = %rec.id,
                                path,
                                error = %e,
                                "failed to unlink expired staging file"
                            );
                        }
                    }
                }
                st.storage.release_reservation(rec.id);
            }
        }
        let _ = db::delete_upload_session(&st.db, rec.id).await;
        st.uploads.take_pending_meta(rec.id);
        st.uploads.remove_session_lock(rec.id);
    }

    st.uploads.prune_expired_grants(now_ts);
    Ok(report)
}

/// Startup sweep (§6.4):
/// 1. Reap all expired `upload_sessions` (aborting R2 multipart / unlinking expired `.part` files).
/// 2. Restore in-flight byte reservations for remaining active `local_fs` sessions.
/// 3. Scan all `LocalFS` `.staging/` directories and unlink orphan `*.part` files not referenced by
///    any active `upload_sessions` row.
pub async fn startup_sweep_and_restore_reservations(st: &AppState) -> LabResult<ReapReport> {
    let mut report = reap_expired_uploads(st).await?;
    let active = db::list_upload_sessions(&st.db).await?;

    let mut active_staging_paths: HashSet<PathBuf> = HashSet::new();
    for rec in &active {
        if rec.storage_backend == ArtifactBackend::LocalFs {
            if let Some(p) = rec.staging_path.as_deref() {
                active_staging_paths.insert(PathBuf::from(p));
            }
            let remaining = rec.max_bytes.saturating_sub(rec.written_bytes);
            if remaining > 0
                && st
                    .storage
                    .reserve_space(
                        rec.id,
                        rec.target_kind.storage_kind(),
                        remaining,
                        "resumed upload session",
                        true,
                    )
                    .is_ok()
            {
                report.restored_reservations += 1;
            }
        }
    }

    // Sweep orphan `.staging/*.part` files across every available LocalFS staging directory.
    let local_view = LocalFsArtifactStore::new(st.config.data_dir.clone(), st.storage.clone());
    for (kind, staging_dir) in local_view.all_staging_dirs() {
        if st.storage.status(kind).usable.is_err() {
            continue;
        }
        let Ok(mut rd) = tokio::fs::read_dir(&staging_dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("part") {
                continue;
            }
            if active_staging_paths.contains(&path) {
                continue;
            }
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {
                    report.unlinked_staging_files += 1;
                    tracing::info!(path = %path.display(), "swept orphan staging upload file");
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "failed to remove orphan staging upload file"
                    );
                }
            }
        }
    }

    Ok(report)
}

/// Spawn the periodic upload TTL reaper on `st.tracker`, respecting `st.shutdown`.
pub fn spawn_upload_reaper(st: AppState) {
    let shutdown = st.shutdown.clone();
    let tracker = st.tracker.clone();
    tracker.spawn(async move {
        let mut interval = tokio::time::interval(UPLOAD_REAPER_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume immediate first tick (startup sweep already ran).
        interval.tick().await;
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = interval.tick() => {
                    match reap_expired_uploads(&st).await {
                        Ok(r) if r.expired_sessions > 0 => {
                            tracing::info!(
                                expired = r.expired_sessions,
                                aborted_r2 = r.aborted_r2_uploads,
                                unlinked_part = r.unlinked_staging_files,
                                "reaped expired upload sessions"
                            );
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!(error = %e, "upload session TTL reaper pass failed");
                        }
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_node_grant_rejects_zero_max_bytes() {
        let mgr = UploadManager::new();
        let grant = mgr.issue_node_grant(
            "node-1",
            None,
            UploadPurpose::Golden,
            0,
            time::Duration::hours(1),
            None,
        );
        let grant_id = Uuid::parse_str(&grant.grant_id).unwrap();

        let err = mgr
            .validate_node_grant(grant_id, "node-1", UploadPurpose::Golden, 1024)
            .expect_err("max_bytes == 0 must never be treated as unlimited");
        assert!(matches!(err, LabError::Invalid { .. }), "got {err:?}");

        let err_zero_size = mgr
            .validate_node_grant(grant_id, "node-1", UploadPurpose::Golden, 0)
            .expect_err("max_bytes == 0 with zero size must also be rejected");
        assert!(
            matches!(err_zero_size, LabError::Invalid { .. }),
            "got {err_zero_size:?}"
        );
    }

    #[test]
    fn validate_node_grant_blocks_replay_after_single_use() {
        let mgr = UploadManager::new();
        let grant = mgr.issue_node_grant(
            "node-1",
            None,
            UploadPurpose::Archive,
            4096,
            time::Duration::hours(6),
            None,
        );
        let grant_id = Uuid::parse_str(&grant.grant_id).unwrap();

        // Over-limit request fails without consuming the grant.
        let over = mgr
            .validate_node_grant(grant_id, "node-1", UploadPurpose::Archive, 8192)
            .expect_err("over-limit size must fail");
        assert!(matches!(over, LabError::Capacity { .. }), "got {over:?}");

        // First valid claim succeeds and marks the grant consumed.
        let rec = mgr
            .validate_node_grant(grant_id, "node-1", UploadPurpose::Archive, 2048)
            .expect("first valid grant claim must succeed");
        assert!(rec.consumed);
        assert_eq!(rec.max_bytes, 4096);

        // Replay of the same active grant must be rejected.
        let replay = mgr
            .validate_node_grant(grant_id, "node-1", UploadPurpose::Archive, 1024)
            .expect_err("replaying an already-consumed grant must be rejected");
        assert!(
            matches!(replay, LabError::Forbidden { .. }),
            "got {replay:?}"
        );
    }

    #[test]
    fn release_node_grant_allows_retry_unless_revoked() {
        let mgr = UploadManager::new();
        let grant = mgr.issue_node_grant(
            "node-1",
            None,
            UploadPurpose::Golden,
            4096,
            time::Duration::hours(6),
            None,
        );
        let grant_id = Uuid::parse_str(&grant.grant_id).unwrap();

        // First claim consumes the grant, blocking concurrent duplicates.
        mgr.validate_node_grant(grant_id, "node-1", UploadPurpose::Golden, 2048)
            .expect("first claim should succeed");
        assert!(matches!(
            mgr.validate_node_grant(grant_id, "node-1", UploadPurpose::Golden, 2048),
            Err(LabError::Forbidden { .. })
        ));

        // Rolling back consumption after a transient failure permits a clean retry.
        mgr.release_node_grant(grant_id);
        mgr.validate_node_grant(grant_id, "node-1", UploadPurpose::Golden, 2048)
            .expect("retry after release_node_grant should succeed");

        // Releasing a revoked grant must never resurrect it.
        mgr.revoke_grant(grant_id);
        mgr.release_node_grant(grant_id);
        assert!(matches!(
            mgr.validate_node_grant(grant_id, "node-1", UploadPurpose::Golden, 2048),
            Err(LabError::Forbidden { .. })
        ));
    }
}
