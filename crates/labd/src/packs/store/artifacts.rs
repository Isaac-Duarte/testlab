//! PostgreSQL CRUD and reference-counting helpers for `pack_artifacts`.

use lab_core::{ArtifactSource, LabError, LabResult, OsFamily, PackArtifactInfo};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db::{Db, DbExt, dec, enc, now};
use crate::packs::{os_db_str, parse_os};

#[derive(FromRow)]
struct ArtifactRow {
    id: Uuid,
    pack_id: Uuid,
    profile_id: Option<Uuid>,
    os: String,
    source: String,
    file_name: String,
    sha256: String,
    size_bytes: i64,
    download_url: Option<String>,
    fetched_at: OffsetDateTime,
    created_at: OffsetDateTime,
}

impl TryFrom<ArtifactRow> for PackArtifactInfo {
    type Error = LabError;
    fn try_from(r: ArtifactRow) -> LabResult<Self> {
        Ok(Self {
            id: r.id,
            pack_id: r.pack_id,
            profile_id: r.profile_id,
            os: parse_os(&r.os)?,
            source: dec(&r.source)?,
            file_name: r.file_name,
            sha256: r.sha256,
            size_bytes: r.size_bytes.max(0) as u64,
            download_url: r.download_url,
            fetched_at: r.fetched_at,
            created_at: r.created_at,
        })
    }
}

pub struct UpsertArtifact {
    pub pack_id: Uuid,
    pub profile_id: Option<Uuid>,
    pub os: OsFamily,
    pub source: ArtifactSource,
    pub file_name: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub download_url: Option<String>,
}

pub async fn list_pack_artifacts(db: &Db, pack_id: Uuid) -> LabResult<Vec<PackArtifactInfo>> {
    let rows: Vec<ArtifactRow> = sqlx::query_as(
        "SELECT * FROM pack_artifacts WHERE pack_id = $1 AND profile_id IS NULL ORDER BY os",
    )
    .bind(pack_id)
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter().map(PackArtifactInfo::try_from).collect()
}

pub async fn list_profile_artifacts(db: &Db, profile_id: Uuid) -> LabResult<Vec<PackArtifactInfo>> {
    let rows: Vec<ArtifactRow> =
        sqlx::query_as("SELECT * FROM pack_artifacts WHERE profile_id = $1 ORDER BY os")
            .bind(profile_id)
            .fetch_all(db)
            .await
            .db()?;
    rows.into_iter().map(PackArtifactInfo::try_from).collect()
}

pub async fn get_pack_artifact(
    db: &Db,
    pack_id: Uuid,
    os: OsFamily,
) -> LabResult<Option<PackArtifactInfo>> {
    let row: Option<ArtifactRow> = sqlx::query_as(
        "SELECT * FROM pack_artifacts WHERE pack_id = $1 AND profile_id IS NULL AND os = $2",
    )
    .bind(pack_id)
    .bind(os_db_str(os))
    .fetch_optional(db)
    .await
    .db()?;
    row.map(PackArtifactInfo::try_from).transpose()
}

pub async fn get_profile_artifact(
    db: &Db,
    profile_id: Uuid,
    os: OsFamily,
) -> LabResult<Option<PackArtifactInfo>> {
    let row: Option<ArtifactRow> =
        sqlx::query_as("SELECT * FROM pack_artifacts WHERE profile_id = $1 AND os = $2")
            .bind(profile_id)
            .bind(os_db_str(os))
            .fetch_optional(db)
            .await
            .db()?;
    row.map(PackArtifactInfo::try_from).transpose()
}

pub async fn get_artifact_by_id(db: &Db, id: Uuid) -> LabResult<Option<PackArtifactInfo>> {
    let row: Option<ArtifactRow> = sqlx::query_as("SELECT * FROM pack_artifacts WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
        .db()?;
    row.map(PackArtifactInfo::try_from).transpose()
}

/// Upsert one `(pack_id, profile_id, os)` artifact record and return `(new_info, replaced_sha256)`.
pub async fn upsert_pack_artifact(
    db: &Db,
    input: UpsertArtifact,
) -> LabResult<(PackArtifactInfo, Option<String>)> {
    let ts = now();
    let id = Uuid::new_v4();
    let os_str = os_db_str(input.os);

    let old_sha: Option<String> = match input.profile_id {
        Some(pid) => sqlx::query_scalar(
            "SELECT sha256 FROM pack_artifacts WHERE profile_id = $1 AND os = $2",
        )
        .bind(pid)
        .bind(os_str)
        .fetch_optional(db)
        .await
        .db()?,
        None => sqlx::query_scalar(
            "SELECT sha256 FROM pack_artifacts WHERE pack_id = $1 AND profile_id IS NULL AND os = $2",
        )
        .bind(input.pack_id)
        .bind(os_str)
        .fetch_optional(db)
        .await
        .db()?,
    };

    let row: ArtifactRow = match input.profile_id {
        Some(pid) => sqlx::query_as(
            "INSERT INTO pack_artifacts (id, pack_id, profile_id, os, source, file_name, sha256,
                                         size_bytes, download_url, fetched_at, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10)
             ON CONFLICT (profile_id, os) WHERE profile_id IS NOT NULL
             DO UPDATE SET source = EXCLUDED.source, file_name = EXCLUDED.file_name,
                           sha256 = EXCLUDED.sha256, size_bytes = EXCLUDED.size_bytes,
                           download_url = EXCLUDED.download_url, fetched_at = EXCLUDED.fetched_at
             RETURNING *",
        )
        .bind(id)
        .bind(input.pack_id)
        .bind(pid)
        .bind(os_str)
        .bind(enc(&input.source)?)
        .bind(&input.file_name)
        .bind(&input.sha256)
        .bind(input.size_bytes as i64)
        .bind(&input.download_url)
        .bind(ts)
        .fetch_one(db)
        .await
        .db()?,
        None => sqlx::query_as(
            "INSERT INTO pack_artifacts (id, pack_id, profile_id, os, source, file_name, sha256,
                                         size_bytes, download_url, fetched_at, created_at)
             VALUES ($1, $2, NULL, $3, $4, $5, $6, $7, $8, $9, $9)
             ON CONFLICT (pack_id, os) WHERE profile_id IS NULL
             DO UPDATE SET source = EXCLUDED.source, file_name = EXCLUDED.file_name,
                           sha256 = EXCLUDED.sha256, size_bytes = EXCLUDED.size_bytes,
                           download_url = EXCLUDED.download_url, fetched_at = EXCLUDED.fetched_at
             RETURNING *",
        )
        .bind(id)
        .bind(input.pack_id)
        .bind(os_str)
        .bind(enc(&input.source)?)
        .bind(&input.file_name)
        .bind(&input.sha256)
        .bind(input.size_bytes as i64)
        .bind(&input.download_url)
        .bind(ts)
        .fetch_one(db)
        .await
        .db()?,
    };

    Ok((PackArtifactInfo::try_from(row)?, old_sha))
}

pub async fn count_artifact_sha256_refs(db: &Db, sha256: &str) -> LabResult<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM pack_artifacts WHERE sha256 = $1")
        .bind(sha256)
        .fetch_one(db)
        .await
        .db()
}
