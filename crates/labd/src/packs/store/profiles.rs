//! PostgreSQL CRUD, sealed-secret, and audience access helpers for `pack_profiles`,
//! `pack_profile_secrets`, `pack_profile_access_groups`, and `pack_profile_access_users`.

use std::collections::{BTreeMap, HashMap};

use lab_core::{
    LabError, LabResult, PackManifest, PackOsOverrides, PackProfile, ResourceVisibility, Role,
};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::ResourceAccessSpec;
use super::artifacts::list_profile_artifacts;
use crate::db::{Db, DbExt, dec, enc, is_foreign_key_violation, is_unique_violation, now};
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
    scope: String,
    owner_id: Option<Uuid>,
    owner_name: Option<String>,
    visibility: String,
    allowed_roles: Json<Vec<Role>>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    machine_count: i64,
}

const PROFILE_SELECT: &str = "SELECT pp.id, pp.pack_id, p.slug AS pack_slug, pp.name,
    pp.params_json, pp.help_overrides_json, pp.os_overrides_json,
    pp.scope, pp.owner_id,
    COALESCE(NULLIF(BTRIM(u.display_name), ''), u.login) AS owner_name,
    pp.visibility, pp.allowed_roles,
    pp.created_at, pp.updated_at,
    (SELECT COUNT(*) FROM machine_packs mp WHERE mp.profile_id = pp.id) AS machine_count
    FROM pack_profiles pp
    JOIN software_packs p ON p.id = pp.pack_id
    LEFT JOIN users u ON u.id = pp.owner_id";

async fn load_profile_access_ids(db: &Db, profile_id: Uuid) -> LabResult<(Vec<Uuid>, Vec<Uuid>)> {
    let groups: Vec<Uuid> = sqlx::query_scalar(
        "SELECT group_id FROM pack_profile_access_groups WHERE profile_id = $1 ORDER BY group_id",
    )
    .bind(profile_id)
    .fetch_all(db)
    .await
    .db()?;
    let users: Vec<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM pack_profile_access_users WHERE profile_id = $1 ORDER BY user_id",
    )
    .bind(profile_id)
    .fetch_all(db)
    .await
    .db()?;
    Ok((groups, users))
}

async fn load_all_profile_access_maps(
    db: &Db,
) -> LabResult<(HashMap<Uuid, Vec<Uuid>>, HashMap<Uuid, Vec<Uuid>>)> {
    let group_rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT profile_id, group_id FROM pack_profile_access_groups ORDER BY profile_id, group_id",
    )
    .fetch_all(db)
    .await
    .db()?;
    let user_rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT profile_id, user_id FROM pack_profile_access_users ORDER BY profile_id, user_id",
    )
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

async fn replace_profile_access_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    profile_id: Uuid,
    access: &ResourceAccessSpec,
) -> LabResult<()> {
    sqlx::query("DELETE FROM pack_profile_access_groups WHERE profile_id = $1")
        .bind(profile_id)
        .execute(&mut **tx)
        .await
        .db()?;
    sqlx::query("DELETE FROM pack_profile_access_users WHERE profile_id = $1")
        .bind(profile_id)
        .execute(&mut **tx)
        .await
        .db()?;

    if access.visibility != ResourceVisibility::Scoped {
        return Ok(());
    }

    for &gid in &access.allowed_group_ids {
        let res = sqlx::query(
            "INSERT INTO pack_profile_access_groups (profile_id, group_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(profile_id)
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
            "INSERT INTO pack_profile_access_users (profile_id, user_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(profile_id)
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

async fn hydrate_profile_with_access(
    db: &Db,
    row: ProfileRow,
    allowed_group_ids: Vec<Uuid>,
    shared_user_ids: Vec<Uuid>,
) -> LabResult<PackProfile> {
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

async fn hydrate_profile(db: &Db, row: ProfileRow) -> LabResult<PackProfile> {
    let (groups, users) = load_profile_access_ids(db, row.id).await?;
    hydrate_profile_with_access(db, row, groups, users).await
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
    let (mut group_map, mut user_map) = load_all_profile_access_maps(db).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let groups = group_map.remove(&row.id).unwrap_or_default();
        let users = user_map.remove(&row.id).unwrap_or_default();
        out.push(hydrate_profile_with_access(db, row, groups, users).await?);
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
        "{PROFILE_SELECT} WHERE LOWER(pp.name) = LOWER($1)
         ORDER BY CASE WHEN pp.scope = 'global' THEN 0 ELSE 1 END, pp.created_at ASC
         LIMIT 1"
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
    reason = "backwards-compatible global profile creation helper"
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
    insert_profile_with_access(
        db,
        sb,
        pack_id,
        name,
        params,
        secrets,
        help_overrides,
        os_overrides,
        &ResourceAccessSpec::global_everyone(),
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "atomic profile + sealed secrets + audience access creation inside a single transaction"
)]
pub async fn insert_profile_with_access(
    db: &Db,
    sb: &SecretBox,
    pack_id: Uuid,
    name: &str,
    params: &BTreeMap<String, serde_json::Value>,
    secrets: &BTreeMap<String, String>,
    help_overrides: &BTreeMap<String, String>,
    os_overrides: &PackOsOverrides,
    access: &ResourceAccessSpec,
) -> LabResult<PackProfile> {
    let id = Uuid::new_v4();
    let ts = now();
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "INSERT INTO pack_profiles (
             id, pack_id, name, params_json, help_overrides_json, os_overrides_json,
             scope, owner_id, visibility, allowed_roles, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)",
    )
    .bind(id)
    .bind(pack_id)
    .bind(name)
    .bind(Json(params))
    .bind(Json(help_overrides))
    .bind(Json(os_overrides))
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
                format!("A pack profile named '{name}' already exists in this scope"),
                Some("Pick a different profile name."),
            ));
        }
        Err(e) => return Err(internal(e)),
    }

    replace_profile_access_rows(&mut tx, id, access).await?;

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
    reason = "atomic profile + secret rotation/clear + audience access update inside a single transaction"
)]
pub async fn update_profile_with_access(
    db: &Db,
    sb: &SecretBox,
    id: Uuid,
    name: &str,
    params: &BTreeMap<String, serde_json::Value>,
    secrets: Option<&BTreeMap<String, String>>,
    clear_secrets: &[String],
    help_overrides: &BTreeMap<String, String>,
    os_overrides: &PackOsOverrides,
    access: &ResourceAccessSpec,
) -> LabResult<PackProfile> {
    let ts = now();
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "UPDATE pack_profiles
         SET name = $2, params_json = $3, help_overrides_json = $4,
             os_overrides_json = $5, visibility = $6, allowed_roles = $7, updated_at = $8
         WHERE id = $1",
    )
    .bind(id)
    .bind(name)
    .bind(Json(params))
    .bind(Json(help_overrides))
    .bind(Json(os_overrides))
    .bind(enc(&access.visibility)?)
    .bind(Json(&access.allowed_roles))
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
                format!("A pack profile named '{name}' already exists in this scope"),
                Some("Pick a different profile name."),
            ));
        }
        Err(e) => return Err(internal(e)),
    }

    replace_profile_access_rows(&mut tx, id, access).await?;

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
