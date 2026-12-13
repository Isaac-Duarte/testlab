//! PostgreSQL CRUD, sealed-secret, audience access, and `GitOps` sync/prune helpers for
//! `runbook_scripts`, `runbook_secrets`, `runbook_access_groups`, and `runbook_access_users`.

use std::collections::{BTreeMap, HashMap, HashSet};

use lab_core::{
    LabError, LabResult, PackSource, ResourceScope, ResourceVisibility, Role, RunbookManifest,
    RunbookScript,
};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::ResourceAccessSpec;
use crate::db::{Db, DbExt, dec, enc, is_foreign_key_violation, is_unique_violation, now};
use crate::error::internal;
use crate::packs::scrub::runbook_secret_aad;
use crate::secrets::SecretBox;

#[derive(FromRow)]
struct RunbookRow {
    id: Uuid,
    slug: String,
    name: String,
    description: String,
    category: String,
    source: String,
    manifest_json: Json<RunbookManifest>,
    scope: String,
    owner_id: Option<Uuid>,
    owner_name: Option<String>,
    visibility: String,
    allowed_roles: Json<Vec<Role>>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
}

const RUNBOOK_SELECT: &str = "SELECT r.id, r.slug, r.name, r.description, r.category, r.source,
    r.manifest_json, r.scope, r.owner_id,
    COALESCE(NULLIF(BTRIM(u.display_name), ''), u.login) AS owner_name,
    r.visibility, r.allowed_roles,
    r.created_at, r.updated_at
    FROM runbook_scripts r
    LEFT JOIN users u ON u.id = r.owner_id";

async fn load_runbook_access_ids(db: &Db, runbook_id: Uuid) -> LabResult<(Vec<Uuid>, Vec<Uuid>)> {
    let groups: Vec<Uuid> = sqlx::query_scalar(
        "SELECT group_id FROM runbook_access_groups WHERE runbook_id = $1 ORDER BY group_id",
    )
    .bind(runbook_id)
    .fetch_all(db)
    .await
    .db()?;
    let users: Vec<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM runbook_access_users WHERE runbook_id = $1 ORDER BY user_id",
    )
    .bind(runbook_id)
    .fetch_all(db)
    .await
    .db()?;
    Ok((groups, users))
}

async fn load_all_runbook_access_maps(
    db: &Db,
) -> LabResult<(HashMap<Uuid, Vec<Uuid>>, HashMap<Uuid, Vec<Uuid>>)> {
    let group_rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT runbook_id, group_id FROM runbook_access_groups ORDER BY runbook_id, group_id",
    )
    .fetch_all(db)
    .await
    .db()?;
    let user_rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT runbook_id, user_id FROM runbook_access_users ORDER BY runbook_id, user_id",
    )
    .fetch_all(db)
    .await
    .db()?;
    let mut group_map: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (rid, gid) in group_rows {
        group_map.entry(rid).or_default().push(gid);
    }
    let mut user_map: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (rid, uid) in user_rows {
        user_map.entry(rid).or_default().push(uid);
    }
    Ok((group_map, user_map))
}

async fn replace_runbook_access_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    runbook_id: Uuid,
    access: &ResourceAccessSpec,
) -> LabResult<()> {
    sqlx::query("DELETE FROM runbook_access_groups WHERE runbook_id = $1")
        .bind(runbook_id)
        .execute(&mut **tx)
        .await
        .db()?;
    sqlx::query("DELETE FROM runbook_access_users WHERE runbook_id = $1")
        .bind(runbook_id)
        .execute(&mut **tx)
        .await
        .db()?;

    if access.visibility != ResourceVisibility::Scoped {
        return Ok(());
    }

    for &gid in &access.allowed_group_ids {
        let res = sqlx::query(
            "INSERT INTO runbook_access_groups (runbook_id, group_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(runbook_id)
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
            "INSERT INTO runbook_access_users (runbook_id, user_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(runbook_id)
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

async fn hydrate_runbook_with_access(
    db: &Db,
    row: RunbookRow,
    allowed_group_ids: Vec<Uuid>,
    shared_user_ids: Vec<Uuid>,
) -> LabResult<RunbookScript> {
    let id = row.id;
    let secret_keys_set: Vec<String> = sqlx::query_scalar(
        "SELECT param_key FROM runbook_secrets WHERE script_id = $1 ORDER BY param_key",
    )
    .bind(id)
    .fetch_all(db)
    .await
    .db()?;
    Ok(RunbookScript {
        id,
        slug: row.slug,
        name: row.name,
        description: row.description,
        category: row.category,
        source: dec(&row.source)?,
        manifest: row.manifest_json.0,
        secret_keys_set,
        scope: dec(&row.scope)?,
        owner_id: row.owner_id,
        owner_name: row.owner_name,
        visibility: dec(&row.visibility)?,
        allowed_roles: row.allowed_roles.0,
        allowed_group_ids,
        shared_user_ids,
        can_edit: false,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

async fn hydrate_runbook(db: &Db, row: RunbookRow) -> LabResult<RunbookScript> {
    let (groups, users) = load_runbook_access_ids(db, row.id).await?;
    hydrate_runbook_with_access(db, row, groups, users).await
}

pub async fn list_runbooks(db: &Db) -> LabResult<Vec<RunbookScript>> {
    let rows: Vec<RunbookRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{RUNBOOK_SELECT} ORDER BY LOWER(r.name)"
    )))
    .fetch_all(db)
    .await
    .db()?;
    let (mut group_map, mut user_map) = load_all_runbook_access_maps(db).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let groups = group_map.remove(&row.id).unwrap_or_default();
        let users = user_map.remove(&row.id).unwrap_or_default();
        out.push(hydrate_runbook_with_access(db, row, groups, users).await?);
    }
    Ok(out)
}

pub async fn get_runbook(db: &Db, id: Uuid) -> LabResult<Option<RunbookScript>> {
    let row: Option<RunbookRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{RUNBOOK_SELECT} WHERE r.id = $1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
    .db()?;
    match row {
        Some(r) => Ok(Some(hydrate_runbook(db, r).await?)),
        None => Ok(None),
    }
}

/// Look up a runbook by slug, preferring global scope over user-scoped runbooks when both exist.
pub async fn get_runbook_by_slug(db: &Db, slug: &str) -> LabResult<Option<RunbookScript>> {
    let row: Option<RunbookRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{RUNBOOK_SELECT} WHERE LOWER(r.slug) = LOWER($1)
         ORDER BY CASE WHEN r.scope = 'global' THEN 0 ELSE 1 END, r.created_at ASC
         LIMIT 1"
    )))
    .bind(slug.trim())
    .fetch_optional(db)
    .await
    .db()?;
    match row {
        Some(r) => Ok(Some(hydrate_runbook(db, r).await?)),
        None => Ok(None),
    }
}

/// List all runbooks matching `slug` across global and user scopes so callers can filter by
/// visibility and resolve deterministically.
pub async fn list_runbooks_by_slug(db: &Db, slug: &str) -> LabResult<Vec<RunbookScript>> {
    let rows: Vec<RunbookRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{RUNBOOK_SELECT} WHERE LOWER(r.slug) = LOWER($1)
         ORDER BY CASE WHEN r.scope = 'global' THEN 0 ELSE 1 END, r.created_at ASC"
    )))
    .bind(slug.trim())
    .fetch_all(db)
    .await
    .db()?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(hydrate_runbook(db, row).await?);
    }
    Ok(out)
}

/// Look up a runbook by slug within a specific `(scope, owner_id)` uniqueness namespace.
pub async fn get_runbook_by_slug_in_scope(
    db: &Db,
    slug: &str,
    scope: ResourceScope,
    owner_id: Option<Uuid>,
) -> LabResult<Option<RunbookScript>> {
    let row: Option<RunbookRow> = match scope {
        ResourceScope::Global => sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{RUNBOOK_SELECT} WHERE r.scope = 'global' AND LOWER(r.slug) = LOWER($1)"
        )))
        .bind(slug.trim())
        .fetch_optional(db)
        .await
        .db()?,
        ResourceScope::User => sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{RUNBOOK_SELECT} WHERE r.scope = 'user' AND r.owner_id = $1 AND LOWER(r.slug) = LOWER($2)"
        )))
        .bind(owner_id)
        .bind(slug.trim())
        .fetch_optional(db)
        .await
        .db()?,
    };
    match row {
        Some(r) => Ok(Some(hydrate_runbook(db, r).await?)),
        None => Ok(None),
    }
}

pub async fn require_runbook(db: &Db, id: Uuid) -> LabResult<RunbookScript> {
    get_runbook(db, id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Runbook {id}")))
}

/// Insert a global/everyone runbook (backwards-compatible helper used by tests & `GitOps` sync).
pub async fn insert_runbook(
    db: &Db,
    sb: &SecretBox,
    manifest: &RunbookManifest,
    source: PackSource,
    secrets: &BTreeMap<String, String>,
) -> LabResult<RunbookScript> {
    insert_runbook_with_access(
        db,
        sb,
        manifest,
        source,
        secrets,
        &ResourceAccessSpec::global_everyone(),
    )
    .await
}

pub async fn insert_runbook_with_access(
    db: &Db,
    sb: &SecretBox,
    manifest: &RunbookManifest,
    source: PackSource,
    secrets: &BTreeMap<String, String>,
    access: &ResourceAccessSpec,
) -> LabResult<RunbookScript> {
    let id = Uuid::new_v4();
    let ts = now();
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "INSERT INTO runbook_scripts (
             id, slug, name, description, category, source, manifest_json,
             scope, owner_id, visibility, allowed_roles, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $12)",
    )
    .bind(id)
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.category)
    .bind(enc(&source)?)
    .bind(Json(manifest))
    .bind(enc(&access.scope)?)
    .bind(access.owner_id)
    .bind(enc(&access.visibility)?)
    .bind(Json(&access.allowed_roles))
    .bind(ts)
    .execute(&mut *tx)
    .await;
    match res {
        Ok(_) => {}
        Err(e) if is_unique_violation(&e) => {
            return Err(LabError::conflict(
                format!(
                    "A runbook with slug '{}' already exists in this scope",
                    manifest.slug
                ),
                Some("Choose a different slug or update the existing runbook."),
            ));
        }
        Err(e) => return Err(internal(e)),
    }

    replace_runbook_access_rows(&mut tx, id, access).await?;

    for (key, plain) in secrets {
        if plain.is_empty() {
            continue;
        }
        let ct = sb.seal(&runbook_secret_aad(id, key), plain)?;
        sqlx::query(
            "INSERT INTO runbook_secrets (script_id, param_key, ciphertext, updated_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(key)
        .bind(ct)
        .bind(ts)
        .execute(&mut *tx)
        .await
        .db()?;
    }

    tx.commit().await.db()?;
    require_runbook(db, id).await
}

pub async fn update_runbook_with_access(
    db: &Db,
    sb: &SecretBox,
    id: Uuid,
    manifest: &RunbookManifest,
    secrets: Option<&BTreeMap<String, String>>,
    clear_secrets: &[String],
    access: &ResourceAccessSpec,
) -> LabResult<RunbookScript> {
    let ts = now();
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "UPDATE runbook_scripts
         SET slug = $2, name = $3, description = $4, category = $5,
             manifest_json = $6, visibility = $7, allowed_roles = $8, updated_at = $9
         WHERE id = $1",
    )
    .bind(id)
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.category)
    .bind(Json(manifest))
    .bind(enc(&access.visibility)?)
    .bind(Json(&access.allowed_roles))
    .bind(ts)
    .execute(&mut *tx)
    .await;
    match res {
        Ok(r) if r.rows_affected() == 0 => {
            return Err(LabError::not_found(format!("Runbook {id}")));
        }
        Ok(_) => {}
        Err(e) if is_unique_violation(&e) => {
            return Err(LabError::conflict(
                format!(
                    "A runbook with slug '{}' already exists in this scope",
                    manifest.slug
                ),
                Some("Choose a different slug."),
            ));
        }
        Err(e) => return Err(internal(e)),
    }

    replace_runbook_access_rows(&mut tx, id, access).await?;

    for key in clear_secrets {
        sqlx::query("DELETE FROM runbook_secrets WHERE script_id = $1 AND param_key = $2")
            .bind(id)
            .bind(key)
            .execute(&mut *tx)
            .await
            .db()?;
    }

    if let Some(map) = secrets {
        for (key, plain) in map {
            if plain.is_empty() {
                sqlx::query("DELETE FROM runbook_secrets WHERE script_id = $1 AND param_key = $2")
                    .bind(id)
                    .bind(key)
                    .execute(&mut *tx)
                    .await
                    .db()?;
            } else {
                let ct = sb.seal(&runbook_secret_aad(id, key), plain)?;
                sqlx::query(
                    "INSERT INTO runbook_secrets (script_id, param_key, ciphertext, updated_at)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (script_id, param_key)
                     DO UPDATE SET ciphertext = EXCLUDED.ciphertext, updated_at = EXCLUDED.updated_at",
                )
                .bind(id)
                .bind(key)
                .bind(ct)
                .bind(ts)
                .execute(&mut *tx)
                .await
                .db()?;
            }
        }
    }

    tx.commit().await.db()?;
    require_runbook(db, id).await
}

pub async fn delete_runbook(db: &Db, id: Uuid) -> LabResult<()> {
    let r = sqlx::query("DELETE FROM runbook_scripts WHERE id = $1")
        .bind(id)
        .execute(db)
        .await
        .db()?;
    if r.rows_affected() == 0 {
        return Err(LabError::not_found(format!("Runbook {id}")));
    }
    Ok(())
}

pub async fn open_runbook_secrets(
    db: &Db,
    sb: &SecretBox,
    script_id: Uuid,
) -> LabResult<BTreeMap<String, String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT param_key, ciphertext FROM runbook_secrets WHERE script_id = $1")
            .bind(script_id)
            .fetch_all(db)
            .await
            .db()?;
    let mut out = BTreeMap::new();
    for (key, ct) in rows {
        let plain = sb.open(&runbook_secret_aad(script_id, &key), &ct)?;
        out.insert(key, plain);
    }
    Ok(out)
}

pub async fn list_all_runbook_secrets_sealed(db: &Db) -> LabResult<Vec<(Uuid, String, String)>> {
    sqlx::query_as("SELECT script_id, param_key, ciphertext FROM runbook_secrets")
        .fetch_all(db)
        .await
        .db()
}

pub async fn upsert_gitops_runbook(
    db: &Db,
    manifest: &RunbookManifest,
) -> LabResult<RunbookScript> {
    if let Some(existing) =
        get_runbook_by_slug_in_scope(db, &manifest.slug, ResourceScope::Global, None).await?
    {
        if existing.source != PackSource::Gitops {
            return Err(LabError::conflict(
                format!(
                    "runbook slug '{}' already exists with source '{:?}' and cannot be overwritten by packs_dir",
                    manifest.slug, existing.source
                ),
                Some("Rename or delete the UI/imported runbook, or change the slug in packs_dir."),
            ));
        }
        let ts = now();
        sqlx::query(
            "UPDATE runbook_scripts
             SET slug = $2, name = $3, description = $4, category = $5,
                 manifest_json = $6, updated_at = $7
             WHERE id = $1",
        )
        .bind(existing.id)
        .bind(&manifest.slug)
        .bind(&manifest.name)
        .bind(&manifest.description)
        .bind(&manifest.category)
        .bind(Json(manifest))
        .bind(ts)
        .execute(db)
        .await
        .db()?;
        return require_runbook(db, existing.id).await;
    }
    let empty_secrets = BTreeMap::new();
    let ephemeral = SecretBox::ephemeral();
    insert_runbook(db, &ephemeral, manifest, PackSource::Gitops, &empty_secrets).await
}

pub async fn prune_missing_gitops_runbooks<S: std::hash::BuildHasher>(
    db: &Db,
    keep_slugs_lower: &HashSet<String, S>,
) -> LabResult<Vec<String>> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, slug FROM runbook_scripts WHERE scope = 'global' AND source = 'gitops'",
    )
    .fetch_all(db)
    .await
    .db()?;
    let mut removed = Vec::new();
    for (id, slug) in rows {
        if keep_slugs_lower.contains(&slug.to_ascii_lowercase()) {
            continue;
        }
        sqlx::query("DELETE FROM runbook_scripts WHERE id = $1")
            .bind(id)
            .execute(db)
            .await
            .db()?;
        removed.push(slug);
    }
    Ok(removed)
}
