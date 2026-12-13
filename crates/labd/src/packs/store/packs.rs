//! PostgreSQL CRUD and `GitOps` sync/prune helpers for `software_packs` and its group/user
//! audience join tables (`pack_access_groups`, `pack_access_users`).

use std::collections::{HashMap, HashSet};

use lab_core::{
    LabError, LabResult, PackArtifactInfo, PackManifest, PackSource, ResourceScope,
    ResourceVisibility, Role, SoftwarePack, SoftwarePackSummary,
};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::ResourceAccessSpec;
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

async fn load_pack_access_ids(db: &Db, pack_id: Uuid) -> LabResult<(Vec<Uuid>, Vec<Uuid>)> {
    let groups: Vec<Uuid> = sqlx::query_scalar(
        "SELECT group_id FROM pack_access_groups WHERE pack_id = $1 ORDER BY group_id",
    )
    .bind(pack_id)
    .fetch_all(db)
    .await
    .db()?;
    let users: Vec<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM pack_access_users WHERE pack_id = $1 ORDER BY user_id",
    )
    .bind(pack_id)
    .fetch_all(db)
    .await
    .db()?;
    Ok((groups, users))
}

async fn load_all_pack_access_maps(
    db: &Db,
) -> LabResult<(HashMap<Uuid, Vec<Uuid>>, HashMap<Uuid, Vec<Uuid>>)> {
    let group_rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT pack_id, group_id FROM pack_access_groups ORDER BY pack_id, group_id",
    )
    .fetch_all(db)
    .await
    .db()?;
    let user_rows: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT pack_id, user_id FROM pack_access_users ORDER BY pack_id, user_id")
            .fetch_all(db)
            .await
            .db()?;
    let mut group_map: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (pid, gid) in group_rows {
        group_map.entry(pid).or_default().push(gid);
    }
    let mut user_map: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (pid, uid) in user_rows {
        user_map.entry(pid).or_default().push(uid);
    }
    Ok((group_map, user_map))
}

async fn replace_pack_access_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    pack_id: Uuid,
    access: &ResourceAccessSpec,
) -> LabResult<()> {
    sqlx::query("DELETE FROM pack_access_groups WHERE pack_id = $1")
        .bind(pack_id)
        .execute(&mut **tx)
        .await
        .db()?;
    sqlx::query("DELETE FROM pack_access_users WHERE pack_id = $1")
        .bind(pack_id)
        .execute(&mut **tx)
        .await
        .db()?;

    if access.visibility != ResourceVisibility::Scoped {
        return Ok(());
    }

    for &gid in &access.allowed_group_ids {
        let res = sqlx::query(
            "INSERT INTO pack_access_groups (pack_id, group_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(pack_id)
        .bind(gid)
        .execute(&mut **tx)
        .await;
        match res {
            Ok(_) => {}
            Err(e) if is_foreign_key_violation(&e) => {
                return Err(LabError::invalid(
                    format!("group '{gid}' does not exist"),
                    Some("Verify group IDs via GET /api/groups."),
                )
                .on_field("allowed_group_ids"));
            }
            Err(e) => return Err(internal(e)),
        }
    }

    for &uid in &access.shared_user_ids {
        let res = sqlx::query(
            "INSERT INTO pack_access_users (pack_id, user_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(pack_id)
        .bind(uid)
        .execute(&mut **tx)
        .await;
        match res {
            Ok(_) => {}
            Err(e) if is_foreign_key_violation(&e) => {
                return Err(LabError::invalid(
                    format!("user '{uid}' does not exist"),
                    Some("Verify user IDs via GET /api/users/directory."),
                )
                .on_field("shared_user_ids"));
            }
            Err(e) => return Err(internal(e)),
        }
    }
    Ok(())
}

pub async fn list_pack_summaries(db: &Db) -> LabResult<Vec<SoftwarePackSummary>> {
    let rows: Vec<PackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PACK_SELECT} ORDER BY LOWER(p.name)"
    )))
    .fetch_all(db)
    .await
    .db()?;
    let (mut group_map, mut user_map) = load_all_pack_access_maps(db).await?;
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
    let Some(row) = row else {
        return Ok(None);
    };
    let artifacts = list_pack_artifacts(db, id).await?;
    let (groups, users) = load_pack_access_ids(db, id).await?;
    Ok(Some(row.into_pack(artifacts, groups, users)?))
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
    let Some(row) = row else {
        return Ok(None);
    };
    let id = row.id;
    let artifacts = list_pack_artifacts(db, id).await?;
    let (groups, users) = load_pack_access_ids(db, id).await?;
    Ok(Some(row.into_pack(artifacts, groups, users)?))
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
    let Some(row) = row else {
        return Ok(None);
    };
    let id = row.id;
    let artifacts = list_pack_artifacts(db, id).await?;
    let (groups, users) = load_pack_access_ids(db, id).await?;
    Ok(Some(row.into_pack(artifacts, groups, users)?))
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

    replace_pack_access_rows(&mut tx, id, access).await?;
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

    replace_pack_access_rows(&mut tx, id, access).await?;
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
    replace_pack_access_rows(&mut tx, id, access).await?;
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
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, slug FROM software_packs WHERE scope = 'global' AND source = 'gitops'",
    )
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
