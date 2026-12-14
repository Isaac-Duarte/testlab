//! PostgreSQL CRUD and `GitOps` sync/prune helpers for `software_packs` and its group/user
//! audience join tables (`pack_access_groups`, `pack_access_users`).

use std::collections::HashSet;

use lab_core::{
    LabError, LabResult, PackArtifactInfo, PackManifest, PackSource, ResourceScope, Role,
    SoftwarePack, SoftwarePackSummary,
};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::ResourceAccessSpec;
use super::artifacts::list_pack_artifacts;
use super::common::{AccessTables, prune_missing_gitops};
use crate::db::{Db, DbExt, dec, enc, is_foreign_key_violation, is_unique_violation, now};
use crate::error::internal;

const PACK_ACCESS: AccessTables = AccessTables {
    groups: "pack_access_groups",
    users: "pack_access_users",
    id_col: "pack_id",
};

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
    scope: String,
    owner_id: Option<Uuid>,
    owner_name: Option<String>,
    visibility: String,
    allowed_roles: Json<Vec<Role>>,
    required_node_labels: Json<Vec<String>>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    profile_count: i64,
    machine_count: i64,
}

impl PackRow {
    fn into_pack(
        self,
        artifacts: Vec<PackArtifactInfo>,
        allowed_group_ids: Vec<Uuid>,
        shared_user_ids: Vec<Uuid>,
    ) -> LabResult<SoftwarePack> {
        let mut manifest = self.manifest_json.0;
        let required_node_labels = if self.required_node_labels.0.is_empty() {
            manifest.required_node_labels.clone()
        } else {
            if manifest.required_node_labels.is_empty() {
                manifest
                    .required_node_labels
                    .clone_from(&self.required_node_labels.0);
            }
            self.required_node_labels.0
        };
        Ok(SoftwarePack {
            id: self.id,
            slug: self.slug,
            name: self.name,
            description: self.description,
            version: self.version,
            category: self.category,
            source: dec(&self.source)?,
            manifest,
            artifacts,
            profile_count: self.profile_count.max(0) as u32,
            machine_count: self.machine_count.max(0) as u32,
            scope: dec(&self.scope)?,
            owner_id: self.owner_id,
            owner_name: self.owner_name,
            visibility: dec(&self.visibility)?,
            allowed_roles: self.allowed_roles.0,
            allowed_group_ids,
            shared_user_ids,
            can_edit: false,
            required_node_labels,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }

    fn into_summary(
        self,
        allowed_group_ids: Vec<Uuid>,
        shared_user_ids: Vec<Uuid>,
    ) -> LabResult<SoftwarePackSummary> {
        let manifest = self.manifest_json.0;
        let required_node_labels = if self.required_node_labels.0.is_empty() {
            manifest.required_node_labels.clone()
        } else {
            self.required_node_labels.0
        };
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
            scope: dec(&self.scope)?,
            owner_id: self.owner_id,
            owner_name: self.owner_name,
            visibility: dec(&self.visibility)?,
            allowed_roles: self.allowed_roles.0,
            allowed_group_ids,
            shared_user_ids,
            can_edit: false,
            required_node_labels,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

const PACK_SELECT: &str = "SELECT p.id, p.slug, p.name, p.description, p.version, p.category,
    p.source, p.manifest_json, p.scope, p.owner_id,
    COALESCE(NULLIF(BTRIM(u.display_name), ''), u.login) AS owner_name,
    p.visibility, p.allowed_roles, p.required_node_labels,
    p.created_at, p.updated_at,
    (SELECT COUNT(*) FROM pack_profiles pp WHERE pp.pack_id = p.id) AS profile_count,
    (SELECT COUNT(*) FROM machine_packs mp WHERE mp.pack_id = p.id) AS machine_count
    FROM software_packs p
    LEFT JOIN users u ON u.id = p.owner_id";

async fn hydrate_pack(db: &Db, row: PackRow) -> LabResult<SoftwarePack> {
    let id = row.id;
    let artifacts = list_pack_artifacts(db, id).await?;
    let (groups, users) = PACK_ACCESS.load_ids(db, id).await?;
    row.into_pack(artifacts, groups, users)
}

pub async fn list_pack_summaries(db: &Db) -> LabResult<Vec<SoftwarePackSummary>> {
    let rows: Vec<PackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PACK_SELECT} ORDER BY LOWER(p.name)"
    )))
    .fetch_all(db)
    .await
    .db()?;
    let (mut group_map, mut user_map) = PACK_ACCESS.load_all_maps(db).await?;
    rows.into_iter()
        .map(|row| {
            let groups = group_map.remove(&row.id).unwrap_or_default();
            let users = user_map.remove(&row.id).unwrap_or_default();
            row.into_summary(groups, users)
        })
        .collect()
}

pub async fn get_pack(db: &Db, id: Uuid) -> LabResult<Option<SoftwarePack>> {
    let row: Option<PackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PACK_SELECT} WHERE p.id = $1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
    .db()?;
    match row {
        Some(row) => Ok(Some(hydrate_pack(db, row).await?)),
        None => Ok(None),
    }
}

/// Look up a pack by slug, preferring global scope over user-scoped packs when both exist.
pub async fn get_pack_by_slug(db: &Db, slug: &str) -> LabResult<Option<SoftwarePack>> {
    let row: Option<PackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PACK_SELECT} WHERE LOWER(p.slug) = LOWER($1)
         ORDER BY CASE WHEN p.scope = 'global' THEN 0 ELSE 1 END, p.created_at ASC
         LIMIT 1"
    )))
    .bind(slug.trim())
    .fetch_optional(db)
    .await
    .db()?;
    match row {
        Some(row) => Ok(Some(hydrate_pack(db, row).await?)),
        None => Ok(None),
    }
}

/// Look up a pack by slug within a specific `(scope, owner_id)` uniqueness namespace.
pub async fn get_pack_by_slug_in_scope(
    db: &Db,
    slug: &str,
    scope: ResourceScope,
    owner_id: Option<Uuid>,
) -> LabResult<Option<SoftwarePack>> {
    let row: Option<PackRow> = match scope {
        ResourceScope::Global => sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{PACK_SELECT} WHERE p.scope = 'global' AND LOWER(p.slug) = LOWER($1)"
        )))
        .bind(slug.trim())
        .fetch_optional(db)
        .await
        .db()?,
        ResourceScope::User => sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{PACK_SELECT} WHERE p.scope = 'user' AND p.owner_id = $1 AND LOWER(p.slug) = LOWER($2)"
        )))
        .bind(owner_id)
        .bind(slug.trim())
        .fetch_optional(db)
        .await
        .db()?,
    };
    match row {
        Some(row) => Ok(Some(hydrate_pack(db, row).await?)),
        None => Ok(None),
    }
}

pub async fn require_pack(db: &Db, id: Uuid) -> LabResult<SoftwarePack> {
    get_pack(db, id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Software pack {id}")))
}

/// Insert a global/everyone pack (backwards-compatible helper used by tests & `GitOps` sync).
pub async fn insert_pack(
    db: &Db,
    manifest: &PackManifest,
    source: PackSource,
) -> LabResult<SoftwarePack> {
    insert_pack_with_access(db, manifest, source, &ResourceAccessSpec::global_everyone()).await
}

/// Insert a pack with explicit scope, owner, visibility, role/group/user access lists, and
/// `required_node_labels` inside a single transaction.
pub async fn insert_pack_with_access(
    db: &Db,
    manifest: &PackManifest,
    source: PackSource,
    access: &ResourceAccessSpec,
) -> LabResult<SoftwarePack> {
    let id = Uuid::new_v4();
    let ts = now();
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "INSERT INTO software_packs (
             id, slug, name, description, version, category, source, manifest_json,
             scope, owner_id, visibility, allowed_roles, required_node_labels,
             created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $14)",
    )
    .bind(id)
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.version)
    .bind(&manifest.category)
    .bind(enc(&source)?)
    .bind(Json(manifest))
    .bind(enc(&access.scope)?)
    .bind(access.owner_id)
    .bind(enc(&access.visibility)?)
    .bind(Json(&access.allowed_roles))
    .bind(Json(&manifest.required_node_labels))
    .bind(ts)
    .execute(&mut *tx)
    .await;
    match res {
        Ok(_) => {}
        Err(e) if is_unique_violation(&e) => {
            return Err(LabError::conflict(
                format!(
                    "A software pack with slug '{}' already exists in this scope",
                    manifest.slug
                ),
                Some("Choose a different slug or update the existing pack."),
            ));
        }
        Err(e) => return Err(internal(e)),
    }

    PACK_ACCESS.replace_rows(&mut tx, id, access).await?;
    tx.commit().await.db()?;
    require_pack(db, id).await
}

/// Update a pack's manifest (keeping existing scope/visibility metadata unchanged).
pub async fn update_pack(db: &Db, id: Uuid, manifest: &PackManifest) -> LabResult<SoftwarePack> {
    let ts = now();
    let res = sqlx::query(
        "UPDATE software_packs
         SET slug = $2, name = $3, description = $4, version = $5, category = $6,
             manifest_json = $7, required_node_labels = $8, updated_at = $9
         WHERE id = $1",
    )
    .bind(id)
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.version)
    .bind(&manifest.category)
    .bind(Json(manifest))
    .bind(Json(&manifest.required_node_labels))
    .bind(ts)
    .execute(db)
    .await;
    match res {
        Ok(r) if r.rows_affected() == 0 => Err(LabError::not_found(format!("Software pack {id}"))),
        Ok(_) => require_pack(db, id).await,
        Err(e) if is_unique_violation(&e) => Err(LabError::conflict(
            format!(
                "A software pack with slug '{}' already exists in this scope",
                manifest.slug
            ),
            Some("Choose a different slug."),
        )),
        Err(e) => Err(internal(e)),
    }
}

/// Update a pack's manifest and audience visibility metadata atomically inside a transaction.
pub async fn update_pack_with_access(
    db: &Db,
    id: Uuid,
    manifest: &PackManifest,
    access: &ResourceAccessSpec,
) -> LabResult<SoftwarePack> {
    let ts = now();
    let mut tx = db.begin().await.db()?;
    let res = sqlx::query(
        "UPDATE software_packs
         SET slug = $2, name = $3, description = $4, version = $5, category = $6,
             manifest_json = $7, required_node_labels = $8,
             visibility = $9, allowed_roles = $10, updated_at = $11
         WHERE id = $1",
    )
    .bind(id)
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.version)
    .bind(&manifest.category)
    .bind(Json(manifest))
    .bind(Json(&manifest.required_node_labels))
    .bind(enc(&access.visibility)?)
    .bind(Json(&access.allowed_roles))
    .bind(ts)
    .execute(&mut *tx)
    .await;
    match res {
        Ok(r) if r.rows_affected() == 0 => {
            return Err(LabError::not_found(format!("Software pack {id}")));
        }
        Ok(_) => {}
        Err(e) if is_unique_violation(&e) => {
            return Err(LabError::conflict(
                format!(
                    "A software pack with slug '{}' already exists in this scope",
                    manifest.slug
                ),
                Some("Choose a different slug."),
            ));
        }
        Err(e) => return Err(internal(e)),
    }

    PACK_ACCESS.replace_rows(&mut tx, id, access).await?;
    tx.commit().await.db()?;
    require_pack(db, id).await
}

/// Update only visibility/sharing metadata on a pack (used for `GitOps` packs whose manifest is
/// read-only).
pub async fn update_pack_access(
    db: &Db,
    id: Uuid,
    access: &ResourceAccessSpec,
) -> LabResult<SoftwarePack> {
    let ts = now();
    let mut tx = db.begin().await.db()?;
    let r = sqlx::query(
        "UPDATE software_packs
         SET visibility = $2, allowed_roles = $3, updated_at = $4
         WHERE id = $1",
    )
    .bind(id)
    .bind(enc(&access.visibility)?)
    .bind(Json(&access.allowed_roles))
    .bind(ts)
    .execute(&mut *tx)
    .await
    .db()?;
    if r.rows_affected() == 0 {
        return Err(LabError::not_found(format!("Software pack {id}")));
    }
    PACK_ACCESS.replace_rows(&mut tx, id, access).await?;
    tx.commit().await.db()?;
    require_pack(db, id).await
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
    if let Some(existing) =
        get_pack_by_slug_in_scope(db, &manifest.slug, ResourceScope::Global, None).await?
    {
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
    prune_missing_gitops(
        db,
        "software_packs",
        keep_slugs_lower,
        Some("keeping removed gitops pack because profiles or machines still reference it"),
    )
    .await
}
