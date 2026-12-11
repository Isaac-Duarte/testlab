//! Persistent resumable upload sessions (`upload_sessions` table, §4.1, §6.4).

use std::str::FromStr as _;

use lab_core::{LabError, LabResult, UploadPurpose};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Db, DbExt, dec, enc, fmt_ts, now, parse_ts};
use crate::config::ArtifactBackend;
use crate::error::internal;

/// Storage target category persisted in `upload_sessions.target_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadTargetKind {
    Data,
    Archive,
    Library,
    Packs,
}

impl UploadTargetKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Archive => "archive",
            Self::Library => "library",
            Self::Packs => "packs",
        }
    }

    pub fn parse(raw: &str) -> LabResult<Self> {
        match raw {
            "data" => Ok(Self::Data),
            "archive" => Ok(Self::Archive),
            "library" => Ok(Self::Library),
            "packs" => Ok(Self::Packs),
            other => Err(LabError::Other(
                format!("bad upload_sessions.target_kind {other:?}").into(),
            )),
        }
    }

    /// Corresponding [`lab_core::StorageKind`] for `LocalFS` space reservations & mount checks.
    #[must_use]
    pub const fn storage_kind(self) -> lab_core::StorageKind {
        match self {
            Self::Data | Self::Packs => lab_core::StorageKind::Data,
            Self::Archive => lab_core::StorageKind::Archive,
            Self::Library => lab_core::StorageKind::Library,
        }
    }
}

/// One persisted row from `upload_sessions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadSessionRecord {
    pub id: Uuid,
    pub node_id: Option<String>,
    pub user_id: Option<Uuid>,
    pub job_id: Option<Uuid>,
    pub purpose: UploadPurpose,
    pub target_kind: UploadTargetKind,
    pub storage_backend: ArtifactBackend,
    pub object_key: String,
    pub r2_upload_id: Option<String>,
    pub part_size_bytes: u64,
    pub expected_sha256: Option<String>,
    pub max_bytes: u64,
    pub written_bytes: u64,
    pub staging_path: Option<String>,
    pub expires_at: OffsetDateTime,
    pub created_at: OffsetDateTime,
}

/// Parameters for inserting a new `upload_sessions` row.
#[derive(Debug, Clone)]
pub struct NewUploadSession<'a> {
    pub id: Uuid,
    pub node_id: Option<&'a str>,
    pub user_id: Option<Uuid>,
    pub job_id: Option<Uuid>,
    pub purpose: UploadPurpose,
    pub target_kind: UploadTargetKind,
    pub storage_backend: ArtifactBackend,
    pub object_key: &'a str,
    pub r2_upload_id: Option<&'a str>,
    pub part_size_bytes: u64,
    pub expected_sha256: Option<&'a str>,
    pub max_bytes: u64,
    pub staging_path: Option<&'a str>,
    pub expires_at: OffsetDateTime,
}

#[derive(FromRow)]
struct UploadSessionRow {
    id: String,
    node_id: Option<String>,
    user_id: Option<String>,
    job_id: Option<String>,
    purpose: String,
    target_kind: String,
    storage_backend: String,
    object_key: String,
    r2_upload_id: Option<String>,
    part_size_bytes: i64,
    expected_sha256: Option<String>,
    max_bytes: i64,
    written_bytes: i64,
    staging_path: Option<String>,
    expires_at: String,
    created_at: String,
}

impl UploadSessionRow {
    fn into_record(self) -> LabResult<UploadSessionRecord> {
        let storage_backend = match self.storage_backend.as_str() {
            "r2" => ArtifactBackend::R2,
            "local_fs" => ArtifactBackend::LocalFs,
            other => {
                return Err(LabError::Other(
                    format!("bad upload_sessions.storage_backend {other:?}").into(),
                ));
            }
        };
        Ok(UploadSessionRecord {
            id: Uuid::from_str(&self.id).map_err(internal)?,
            node_id: self.node_id,
            user_id: self
                .user_id
                .as_deref()
                .map(Uuid::from_str)
                .transpose()
                .map_err(internal)?,
            job_id: self
                .job_id
                .as_deref()
                .map(Uuid::from_str)
                .transpose()
                .map_err(internal)?,
            purpose: dec(&self.purpose)?,
            target_kind: UploadTargetKind::parse(&self.target_kind)?,
            storage_backend,
            object_key: self.object_key,
            r2_upload_id: self.r2_upload_id,
            part_size_bytes: self.part_size_bytes.max(0) as u64,
            expected_sha256: self.expected_sha256,
            max_bytes: self.max_bytes.max(0) as u64,
            written_bytes: self.written_bytes.max(0) as u64,
            staging_path: self.staging_path,
            expires_at: parse_ts(&self.expires_at)?,
            created_at: parse_ts(&self.created_at)?,
        })
    }
}

/// Insert a new resumable upload session row.
pub async fn insert_upload_session(
    db: &Db,
    input: &NewUploadSession<'_>,
) -> LabResult<UploadSessionRecord> {
    let created_at = now();
    let row = sqlx::query_as::<_, UploadSessionRow>(
        "INSERT INTO upload_sessions (
             id, node_id, user_id, job_id, purpose, target_kind, storage_backend,
             object_key, r2_upload_id, part_size_bytes, expected_sha256,
             max_bytes, written_bytes, staging_path, expires_at, created_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 0, $13, $14, $15)
         RETURNING id, node_id, user_id, job_id, purpose, target_kind, storage_backend,
                   object_key, r2_upload_id, part_size_bytes, expected_sha256,
                   max_bytes, written_bytes, staging_path, expires_at, created_at",
    )
    .bind(input.id.to_string())
    .bind(input.node_id)
    .bind(input.user_id.map(|u| u.to_string()))
    .bind(input.job_id.map(|j| j.to_string()))
    .bind(enc(&input.purpose)?)
    .bind(input.target_kind.as_str())
    .bind(input.storage_backend.as_str())
    .bind(input.object_key)
    .bind(input.r2_upload_id)
    .bind(input.part_size_bytes as i64)
    .bind(input.expected_sha256)
    .bind(input.max_bytes as i64)
    .bind(input.staging_path)
    .bind(fmt_ts(input.expires_at))
    .bind(fmt_ts(created_at))
    .fetch_one(db)
    .await
    .db()?;
    row.into_record()
}

/// Fetch one upload session by UUID.
pub async fn get_upload_session(db: &Db, id: Uuid) -> LabResult<Option<UploadSessionRecord>> {
    let row = sqlx::query_as::<_, UploadSessionRow>(
        "SELECT id, node_id, user_id, job_id, purpose, target_kind, storage_backend,
                object_key, r2_upload_id, part_size_bytes, expected_sha256,
                max_bytes, written_bytes, staging_path, expires_at, created_at
         FROM upload_sessions
         WHERE id = $1",
    )
    .bind(id.to_string())
    .fetch_optional(db)
    .await
    .db()?;
    row.map(UploadSessionRow::into_record).transpose()
}

/// Atomically advance `written_bytes` from `expected_offset` to `new_offset` (CAS guard against
/// concurrent `PATCH` chunks racing on the same upload session).
///
/// Returns `Ok(true)` if updated, `Ok(false)` if another request already moved `written_bytes` or
/// the session disappeared.
pub async fn advance_upload_written_bytes(
    db: &Db,
    id: Uuid,
    expected_offset: u64,
    new_offset: u64,
) -> LabResult<bool> {
    let res = sqlx::query(
        "UPDATE upload_sessions
         SET written_bytes = $3
         WHERE id = $1 AND written_bytes = $2",
    )
    .bind(id.to_string())
    .bind(expected_offset as i64)
    .bind(new_offset as i64)
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() == 1)
}

/// Update `expires_at` on an upload session (used by tests to simulate expired uploads cleanly).
pub async fn set_upload_session_expires_at(
    db: &Db,
    id: Uuid,
    expires_at: OffsetDateTime,
) -> LabResult<bool> {
    let res = sqlx::query("UPDATE upload_sessions SET expires_at = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(fmt_ts(expires_at))
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected() == 1)
}

/// Delete an upload session row by UUID, returning the removed row if it existed.
pub async fn delete_upload_session(db: &Db, id: Uuid) -> LabResult<Option<UploadSessionRecord>> {
    let row = sqlx::query_as::<_, UploadSessionRow>(
        "DELETE FROM upload_sessions
         WHERE id = $1
         RETURNING id, node_id, user_id, job_id, purpose, target_kind, storage_backend,
                   object_key, r2_upload_id, part_size_bytes, expected_sha256,
                   max_bytes, written_bytes, staging_path, expires_at, created_at",
    )
    .bind(id.to_string())
    .fetch_optional(db)
    .await
    .db()?;
    row.map(UploadSessionRow::into_record).transpose()
}

/// List all upload sessions whose `expires_at <= now_ts`.
pub async fn list_expired_upload_sessions(
    db: &Db,
    now_ts: OffsetDateTime,
) -> LabResult<Vec<UploadSessionRecord>> {
    let rows = sqlx::query_as::<_, UploadSessionRow>(
        "SELECT id, node_id, user_id, job_id, purpose, target_kind, storage_backend,
                object_key, r2_upload_id, part_size_bytes, expected_sha256,
                max_bytes, written_bytes, staging_path, expires_at, created_at
         FROM upload_sessions
         WHERE expires_at <= $1
         ORDER BY created_at ASC",
    )
    .bind(fmt_ts(now_ts))
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(UploadSessionRow::into_record)
        .collect()
}

/// List all currently tracked upload sessions (used on startup to restore `LocalFS` byte
/// reservations and avoid sweeping active `.staging/*.part` files).
pub async fn list_upload_sessions(db: &Db) -> LabResult<Vec<UploadSessionRecord>> {
    let rows = sqlx::query_as::<_, UploadSessionRow>(
        "SELECT id, node_id, user_id, job_id, purpose, target_kind, storage_backend,
                object_key, r2_upload_id, part_size_bytes, expected_sha256,
                max_bytes, written_bytes, staging_path, expires_at, created_at
         FROM upload_sessions
         ORDER BY created_at ASC",
    )
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(UploadSessionRow::into_record)
        .collect()
}
