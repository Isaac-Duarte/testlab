//! PostgreSQL CRUD and sealed-secret helpers for `pack_profiles` and `pack_profile_secrets`.

use std::collections::BTreeMap;

use lab_core::{LabError, LabResult, PackManifest, PackOsOverrides, PackProfile};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::artifacts::list_profile_artifacts;
use crate::db::{Db, DbExt, is_unique_violation, now};
use crate::error::internal;
use crate::packs::scrub::pack_secret_aad;
use crate::secrets::SecretBox;

#[derive(FromRow)]
struct ProfileRow {
    id: Uuid,
    pack_id: Uuid,
    pack_slug: String,
    name: String,
    params_json: Json<BTreeMap<String, serde_json::Value>>,
    help_overrides_json: Json<BTreeMap<String, String>>,
    os_overrides_json: Json<PackOsOverrides>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    machine_count: i64,
}

const PROFILE_SELECT: &str = "SELECT pp.id, pp.pack_id, p.slug AS pack_slug, pp.name,
    pp.params_json, pp.help_overrides_json, pp.os_overrides_json,
    pp.created_at, pp.updated_at,
    (SELECT COUNT(*) FROM machine_packs mp WHERE mp.profile_id = pp.id) AS machine_count
    FROM pack_profiles pp
    JOIN software_packs p ON p.id = pp.pack_id";

async fn hydrate_profile(db: &Db, row: ProfileRow) -> LabResult<PackProfile> {
    let id = row.id;
    let secret_keys_set: Vec<String> = sqlx::query_scalar(
        "SELECT param_key FROM pack_profile_secrets WHERE profile_id = $1 ORDER BY param_key",
    )
    .bind(id)
    .fetch_all(db)
    .await
    .db()?;
    let artifacts = list_profile_artifacts(db, id).await?;
    Ok(PackProfile {
        id,
        pack_id: row.pack_id,
        pack_slug: row.pack_slug,
        name: row.name,
        params: row.params_json.0,
        secret_keys_set,
        help_overrides: row.help_overrides_json.0,
        os_overrides: row.os_overrides_json.0,
        artifacts,
        machine_count: row.machine_count.max(0) as u32,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

pub async fn list_profiles(db: &Db, pack_id: Option<Uuid>) -> LabResult<Vec<PackProfile>> {
    let rows: Vec<ProfileRow> = match pack_id {
        Some(pid) => sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{PROFILE_SELECT} WHERE pp.pack_id = $1 ORDER BY LOWER(pp.name)"
        )))
        .bind(pid)
        .fetch_all(db)
        .await
        .db()?,
        None => sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{PROFILE_SELECT} ORDER BY LOWER(pp.name)"
        )))
        .fetch_all(db)
        .await
        .db()?,
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(hydrate_profile(db, row).await?);
    }
    Ok(out)
}

pub async fn get_profile(db: &Db, id: Uuid) -> LabResult<Option<PackProfile>> {
    let row: Option<ProfileRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PROFILE_SELECT} WHERE pp.id = $1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
    .db()?;
    match row {
        Some(r) => Ok(Some(hydrate_profile(db, r).await?)),
        None => Ok(None),
    }
}

pub async fn get_profile_by_name(db: &Db, name: &str) -> LabResult<Option<PackProfile>> {
    let row: Option<ProfileRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{PROFILE_SELECT} WHERE LOWER(pp.name) = LOWER($1)"
    )))
    .bind(name.trim())
    .fetch_optional(db)
    .await
    .db()?;
    match row {
        Some(r) => Ok(Some(hydrate_profile(db, r).await?)),
        None => Ok(None),
    }
}

pub async fn require_profile(db: &Db, id: Uuid) -> LabResult<PackProfile> {
    get_profile(db, id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Pack profile {id}")))
}

#[expect(
    clippy::too_many_arguments,
    reason = "atomic profile + sealed secrets creation inside a single transaction"
)]
pub async fn insert_profile(
    db: &Db,
    sb: &SecretBox,
    pack_id: Uuid,
    name: &str,
    params: &BTreeMap<String, serde_json::Value>,
    secrets: &BTreeMap<String, String>,
    help_overrides: &BTreeMap<String, String>,
    os_overrides: &PackOsOverrides,
) -> LabResult<PackProfile> {
    let id = Uuid::new_v4();
    let ts = now();
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "INSERT INTO pack_profiles (id, pack_id, name, params_json, help_overrides_json,
                                    os_overrides_json, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(id)
    .bind(pack_id)
    .bind(name)
    .bind(Json(params))
    .bind(Json(help_overrides))
    .bind(Json(os_overrides))
    .bind(ts)
    .execute(&mut *tx)
    .await;
    match res {
        Ok(_) => {}
        Err(e) if is_unique_violation(&e) => {
            return Err(LabError::conflict(
                format!("A pack profile named '{name}' already exists"),
                Some("Pick a different profile name."),
            ));
        }
        Err(e) => return Err(internal(e)),
    }

    for (key, plain) in secrets {
        if plain.is_empty() {
            continue;
        }
        let ct = sb.seal(&pack_secret_aad(id, key), plain)?;
        sqlx::query(
            "INSERT INTO pack_profile_secrets (profile_id, param_key, ciphertext, updated_at)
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
    require_profile(db, id).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "atomic profile + secret rotation/clear update inside a single transaction"
)]
pub async fn update_profile(
    db: &Db,
    sb: &SecretBox,
    id: Uuid,
    name: &str,
    params: &BTreeMap<String, serde_json::Value>,
    secrets: Option<&BTreeMap<String, String>>,
    clear_secrets: &[String],
    help_overrides: &BTreeMap<String, String>,
    os_overrides: &PackOsOverrides,
) -> LabResult<PackProfile> {
    let ts = now();
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "UPDATE pack_profiles
         SET name = $2, params_json = $3, help_overrides_json = $4,
             os_overrides_json = $5, updated_at = $6
         WHERE id = $1",
    )
    .bind(id)
    .bind(name)
    .bind(Json(params))
    .bind(Json(help_overrides))
    .bind(Json(os_overrides))
    .bind(ts)
    .execute(&mut *tx)
    .await;
    match res {
        Ok(r) if r.rows_affected() == 0 => {
            return Err(LabError::not_found(format!("Pack profile {id}")));
        }
        Ok(_) => {}
        Err(e) if is_unique_violation(&e) => {
            return Err(LabError::conflict(
                format!("A pack profile named '{name}' already exists"),
                Some("Pick a different profile name."),
            ));
        }
        Err(e) => return Err(internal(e)),
    }

    for key in clear_secrets {
        sqlx::query("DELETE FROM pack_profile_secrets WHERE profile_id = $1 AND param_key = $2")
            .bind(id)
            .bind(key)
            .execute(&mut *tx)
            .await
            .db()?;
    }

    if let Some(map) = secrets {
        for (key, plain) in map {
            if plain.is_empty() {
                sqlx::query(
                    "DELETE FROM pack_profile_secrets WHERE profile_id = $1 AND param_key = $2",
                )
                .bind(id)
                .bind(key)
                .execute(&mut *tx)
                .await
                .db()?;
            } else {
                let ct = sb.seal(&pack_secret_aad(id, key), plain)?;
                sqlx::query(
                    "INSERT INTO pack_profile_secrets (profile_id, param_key, ciphertext, updated_at)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (profile_id, param_key)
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
    require_profile(db, id).await
}

/// Delete a pack profile and return cascaded artifact SHA-256s for ref-counted blob GC.
pub async fn delete_profile(db: &Db, id: Uuid) -> LabResult<Vec<String>> {
    let shas: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT sha256 FROM pack_artifacts WHERE profile_id = $1")
            .bind(id)
            .fetch_all(db)
            .await
            .db()?;

    let r = sqlx::query("DELETE FROM pack_profiles WHERE id = $1")
        .bind(id)
        .execute(db)
        .await
        .db()?;
    if r.rows_affected() == 0 {
        return Err(LabError::not_found(format!("Pack profile {id}")));
    }
    Ok(shas)
}

/// Decrypt all secrets stored on `profile_id`.
pub async fn open_profile_secrets(
    db: &Db,
    sb: &SecretBox,
    profile_id: Uuid,
) -> LabResult<BTreeMap<String, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT param_key, ciphertext FROM pack_profile_secrets WHERE profile_id = $1",
    )
    .bind(profile_id)
    .fetch_all(db)
    .await
    .db()?;
    let mut out = BTreeMap::new();
    for (key, ct) in rows {
        let plain = sb.open(&pack_secret_aad(profile_id, &key), &ct)?;
        out.insert(key, plain);
    }
    Ok(out)
}

/// Decrypt one secret parameter on `profile_id` (used for audited reveal).
pub async fn open_profile_secret(
    db: &Db,
    sb: &SecretBox,
    profile_id: Uuid,
    param_key: &str,
) -> LabResult<String> {
    let ct: Option<String> = sqlx::query_scalar(
        "SELECT ciphertext FROM pack_profile_secrets WHERE profile_id = $1 AND param_key = $2",
    )
    .bind(profile_id)
    .bind(param_key)
    .fetch_optional(db)
    .await
    .db()?;
    let Some(ct) = ct else {
        return Err(LabError::not_found(format!(
            "Secret parameter '{param_key}' on profile {profile_id}"
        )));
    };
    sb.open(&pack_secret_aad(profile_id, param_key), &ct)
}

pub async fn list_all_profile_secrets_sealed(db: &Db) -> LabResult<Vec<(Uuid, String, String)>> {
    sqlx::query_as("SELECT profile_id, param_key, ciphertext FROM pack_profile_secrets")
        .fetch_all(db)
        .await
        .db()
}

pub async fn list_all_scrubbable_profile_param_values(
    db: &Db,
) -> LabResult<Vec<serde_json::Value>> {
    let rows: Vec<(serde_json::Value, serde_json::Value)> = sqlx::query_as(
        "SELECT p.manifest_json, pp.params_json
         FROM pack_profiles pp
         JOIN software_packs p ON p.id = pp.pack_id",
    )
    .fetch_all(db)
    .await
    .db()?;
    let mut out = Vec::new();
    for (m_val, p_val) in rows {
        let Ok(manifest) = serde_json::from_value::<PackManifest>(m_val) else {
            continue;
        };
        let Ok(params) = serde_json::from_value::<BTreeMap<String, serde_json::Value>>(p_val)
        else {
            continue;
        };
        for def in &manifest.params {
            if def.effective_scrub()
                && let Some(val) = params.get(&def.key)
            {
                out.push(val.clone());
            }
        }
    }
    Ok(out)
}
