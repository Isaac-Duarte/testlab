//! PostgreSQL CRUD and `GitOps` sync/prune helpers for `software_packs`.

use std::collections::HashSet;

use lab_core::{
    LabError, LabResult, PackArtifactInfo, PackManifest, PackSource, SoftwarePack,
    SoftwarePackSummary,
};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::artifacts::list_pack_artifacts;
use crate::db::{Db, DbExt, dec, enc, is_foreign_key_violation, is_unique_violation, now};
use crate::error::internal;

#[derive(FromRow)]
struct PackRow {
    id: Uuid,
    slug: String,
    name: String,
    description: String,
    version: String,
    category: String,
    source: String,
    manifest_json: Json<PackManifest>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    profile_count: i64,
    machine_count: i64,
}

impl PackRow {
    fn into_pack(self, artifacts: Vec<PackArtifactInfo>) -> LabResult<SoftwarePack> {
        Ok(SoftwarePack {
            id: self.id,
            slug: self.slug,
            name: self.name,
            description: self.description,
            version: self.version,
            category: self.category,
            source: dec(&self.source)?,
            manifest: self.manifest_json.0,
            artifacts,
            profile_count: self.profile_count.max(0) as u32,
            machine_count: self.machine_count.max(0) as u32,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }

    fn into_summary(self) -> LabResult<SoftwarePackSummary> {
        let manifest = self.manifest_json.0;
        Ok(SoftwarePackSummary {
            id: self.id,
            slug: self.slug,
            name: self.name,
            description: self.description,
            version: self.version,
            category: self.category,
            source: dec(&self.source)?,
            supported_os: manifest.os.supported_os(),
            requires_profile: manifest.requires_profile(),
            profile_count: self.profile_count.max(0) as u32,
            machine_count: self.machine_count.max(0) as u32,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

const PACK_SELECT: &str = "SELECT p.id, p.slug, p.name, p.description, p.version, p.category,
    p.source, p.manifest_json, p.created_at, p.updated_at,
    (SELECT COUNT(*) FROM pack_profiles pp WHERE pp.pack_id = p.id) AS profile_count,
    (SELECT COUNT(*) FROM machine_packs mp WHERE mp.pack_id = p.id) AS machine_count
    FROM software_packs p";

pub async fn list_pack_summaries(db: &Db) -> LabResult<Vec<SoftwarePackSummary>> {
    let rows: Vec<PackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PACK_SELECT} ORDER BY LOWER(p.name)"
    )))
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter().map(PackRow::into_summary).collect()
}

pub async fn get_pack(db: &Db, id: Uuid) -> LabResult<Option<SoftwarePack>> {
    let row: Option<PackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PACK_SELECT} WHERE p.id = $1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
    .db()?;
    let Some(row) = row else {
        return Ok(None);
    };
    let artifacts = list_pack_artifacts(db, id).await?;
    Ok(Some(row.into_pack(artifacts)?))
}

pub async fn get_pack_by_slug(db: &Db, slug: &str) -> LabResult<Option<SoftwarePack>> {
    let row: Option<PackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PACK_SELECT} WHERE LOWER(p.slug) = LOWER($1)"
    )))
    .bind(slug.trim())
    .fetch_optional(db)
    .await
    .db()?;
    let Some(row) = row else {
        return Ok(None);
    };
    let artifacts = list_pack_artifacts(db, row.id).await?;
    Ok(Some(row.into_pack(artifacts)?))
}

pub async fn require_pack(db: &Db, id: Uuid) -> LabResult<SoftwarePack> {
    get_pack(db, id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Software pack {id}")))
}

pub async fn insert_pack(
    db: &Db,
    manifest: &PackManifest,
    source: PackSource,
) -> LabResult<SoftwarePack> {
    let id = Uuid::new_v4();
    let ts = now();
    let res = sqlx::query(
        "INSERT INTO software_packs (id, slug, name, description, version, category, source,
                                     manifest_json, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)",
    )
    .bind(id)
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.version)
    .bind(&manifest.category)
    .bind(enc(&source)?)
    .bind(Json(manifest))
    .bind(ts)
    .execute(db)
    .await;
    match res {
        Ok(_) => require_pack(db, id).await,
        Err(e) if is_unique_violation(&e) => Err(LabError::conflict(
            format!(
                "A software pack with slug '{}' already exists",
                manifest.slug
            ),
            Some("Choose a different slug or update the existing pack."),
        )),
        Err(e) => Err(internal(e)),
    }
}

pub async fn update_pack(db: &Db, id: Uuid, manifest: &PackManifest) -> LabResult<SoftwarePack> {
    let ts = now();
    let res = sqlx::query(
        "UPDATE software_packs
         SET slug = $2, name = $3, description = $4, version = $5, category = $6,
             manifest_json = $7, updated_at = $8
         WHERE id = $1",
    )
    .bind(id)
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.version)
    .bind(&manifest.category)
    .bind(Json(manifest))
    .bind(ts)
    .execute(db)
    .await;
    match res {
        Ok(r) if r.rows_affected() == 0 => Err(LabError::not_found(format!("Software pack {id}"))),
        Ok(_) => require_pack(db, id).await,
        Err(e) if is_unique_violation(&e) => Err(LabError::conflict(
            format!(
                "A software pack with slug '{}' already exists",
                manifest.slug
            ),
            Some("Choose a different slug."),
        )),
        Err(e) => Err(internal(e)),
    }
}

/// Delete a pack and return any artifact SHA-256 digests that were cascaded so the caller can GC blobs.
pub async fn delete_pack(db: &Db, id: Uuid) -> LabResult<Vec<String>> {
    let shas: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT sha256 FROM pack_artifacts WHERE pack_id = $1")
            .bind(id)
            .fetch_all(db)
            .await
            .db()?;

    let res = sqlx::query("DELETE FROM software_packs WHERE id = $1")
        .bind(id)
        .execute(db)
        .await;
    match res {
        Ok(r) if r.rows_affected() == 0 => Err(LabError::not_found(format!("Software pack {id}"))),
        Ok(_) => Ok(shas),
        Err(e) if is_foreign_key_violation(&e) => Err(LabError::conflict(
            "Cannot delete a software pack that still has profiles or machine installations",
            Some("Delete its profiles and uninstall it from machines first."),
        )),
        Err(e) => Err(internal(e)),
    }
}

pub async fn upsert_gitops_pack(db: &Db, manifest: &PackManifest) -> LabResult<SoftwarePack> {
    if let Some(existing) = get_pack_by_slug(db, &manifest.slug).await? {
        if existing.source != PackSource::Gitops {
            return Err(LabError::conflict(
                format!(
                    "pack slug '{}' already exists with source '{:?}' and cannot be overwritten by packs_dir",
                    manifest.slug, existing.source
                ),
                Some("Rename or delete the UI/imported pack, or change the slug in packs_dir."),
            ));
        }
        return update_pack(db, existing.id, manifest).await;
    }
    insert_pack(db, manifest, PackSource::Gitops).await
}

pub async fn prune_missing_gitops_packs<S: std::hash::BuildHasher>(
    db: &Db,
    keep_slugs_lower: &HashSet<String, S>,
) -> LabResult<Vec<String>> {
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, slug FROM software_packs WHERE source = 'gitops'")
            .fetch_all(db)
            .await
            .db()?;
    let mut removed = Vec::new();
    for (id, slug) in rows {
        if keep_slugs_lower.contains(&slug.to_ascii_lowercase()) {
            continue;
        }
        match sqlx::query("DELETE FROM software_packs WHERE id = $1")
            .bind(id)
            .execute(db)
            .await
        {
            Ok(_) => removed.push(slug),
            Err(e) if is_foreign_key_violation(&e) => {
                tracing::warn!(
                    slug = %slug,
                    "keeping removed gitops pack because profiles or machines still reference it"
                );
            }
            Err(e) => return Err(internal(e)),
        }
    }
    Ok(removed)
}
