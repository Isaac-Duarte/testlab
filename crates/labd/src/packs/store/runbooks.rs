//! PostgreSQL CRUD, sealed-secret, and `GitOps` sync/prune helpers for `runbook_scripts` and
//! `runbook_secrets`.

use std::collections::{BTreeMap, HashSet};

use lab_core::{LabError, LabResult, PackSource, RunbookManifest, RunbookScript};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db::{Db, DbExt, dec, enc, is_unique_violation, now};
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
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
}

const RUNBOOK_SELECT: &str = "SELECT id, slug, name, description, category, source,
    manifest_json, created_at, updated_at
    FROM runbook_scripts";

async fn hydrate_runbook(db: &Db, row: RunbookRow) -> LabResult<RunbookScript> {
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
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

pub async fn list_runbooks(db: &Db) -> LabResult<Vec<RunbookScript>> {
    let rows: Vec<RunbookRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{RUNBOOK_SELECT} ORDER BY LOWER(name)"
    )))
    .fetch_all(db)
    .await
    .db()?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(hydrate_runbook(db, row).await?);
    }
    Ok(out)
}

pub async fn get_runbook(db: &Db, id: Uuid) -> LabResult<Option<RunbookScript>> {
    let row: Option<RunbookRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{RUNBOOK_SELECT} WHERE id = $1"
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

pub async fn get_runbook_by_slug(db: &Db, slug: &str) -> LabResult<Option<RunbookScript>> {
    let row: Option<RunbookRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{RUNBOOK_SELECT} WHERE LOWER(slug) = LOWER($1)"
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

pub async fn require_runbook(db: &Db, id: Uuid) -> LabResult<RunbookScript> {
    get_runbook(db, id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Runbook {id}")))
}

pub async fn insert_runbook(
    db: &Db,
    sb: &SecretBox,
    manifest: &RunbookManifest,
    source: PackSource,
    secrets: &BTreeMap<String, String>,
) -> LabResult<RunbookScript> {
    let id = Uuid::new_v4();
    let ts = now();
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "INSERT INTO runbook_scripts (id, slug, name, description, category, source,
                                      manifest_json, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(id)
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.category)
    .bind(enc(&source)?)
    .bind(Json(manifest))
    .bind(ts)
    .execute(&mut *tx)
    .await;
    match res {
        Ok(_) => {}
        Err(e) if is_unique_violation(&e) => {
            return Err(LabError::conflict(
                format!("A runbook with slug '{}' already exists", manifest.slug),
                Some("Choose a different slug or update the existing runbook."),
            ));
        }
        Err(e) => return Err(internal(e)),
    }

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

pub async fn update_runbook(
    db: &Db,
    sb: &SecretBox,
    id: Uuid,
    manifest: &RunbookManifest,
    secrets: Option<&BTreeMap<String, String>>,
    clear_secrets: &[String],
) -> LabResult<RunbookScript> {
    let ts = now();
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "UPDATE runbook_scripts
         SET slug = $2, name = $3, description = $4, category = $5,
             manifest_json = $6, updated_at = $7
         WHERE id = $1",
    )
    .bind(id)
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.category)
    .bind(Json(manifest))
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
                format!("A runbook with slug '{}' already exists", manifest.slug),
                Some("Choose a different slug."),
            ));
        }
        Err(e) => return Err(internal(e)),
    }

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
    if let Some(existing) = get_runbook_by_slug(db, &manifest.slug).await? {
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
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, slug FROM runbook_scripts WHERE source = 'gitops'")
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
