//! PostgreSQL CRUD for ADR-0008 Software Packs, Pack Profiles, Artifacts, Machine Packs,
//! Guided Steps, and Runbook Scripts.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use lab_core::{
    ArtifactSource, HealthState, LabError, LabResult, MachinePackDetail, MachinePackSummary,
    OsFamily, PackArtifactInfo, PackGuidedStepState, PackLogsInfo, PackManifest, PackMode,
    PackOsOverrides, PackProfile, PackSource, RunbookManifest, RunbookScript, SnapshotPackState,
    SoftwarePack, SoftwarePackSummary, StructuredHealthResult,
};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::scrub::{pack_secret_aad, runbook_secret_aad};
use super::{os_db_str, parse_os};
use crate::auth::{AuthMethod, CurrentUser};
use crate::db::{
    Db, DbExt, dec, enc, fmt_ts, is_foreign_key_violation, is_unique_violation, now, parse_ts, uuid,
};
use crate::error::internal;
use crate::secrets::SecretBox;

fn to_json_text<T: serde::Serialize>(val: &T) -> LabResult<String> {
    serde_json::to_string(val).map_err(internal)
}

fn from_json_text<T: serde::de::DeserializeOwned>(raw: &str) -> LabResult<T> {
    serde_json::from_str(raw)
        .map_err(|e| LabError::Other(format!("corrupt JSONB payload in database: {e}").into()))
}

/// Whether the caller may see full admin authoring details (script bodies & non-`member_visible`
/// profile params). Per §9.7, ONLY human Admin sessions get unsanitized views; members AND all
/// Bearer API tokens receive sanitized views.
pub fn is_admin_human(user: &CurrentUser) -> bool {
    user.is_admin() && !matches!(user.auth_method(), AuthMethod::ApiToken(_))
}

/// Strip script bodies from a [`SoftwarePack`] for non-admin-human callers.
#[must_use]
pub fn sanitize_pack_for_caller(mut pack: SoftwarePack, user: &CurrentUser) -> SoftwarePack {
    if !is_admin_human(user) {
        pack.manifest = pack.manifest.sanitized_for_member();
    }
    pack
}

/// Strip non-`member_visible` parameters from a [`PackProfile`] for non-admin-human callers.
#[must_use]
pub fn sanitize_profile_for_caller(
    mut profile: PackProfile,
    manifest: &PackManifest,
    user: &CurrentUser,
) -> PackProfile {
    if !is_admin_human(user) {
        let visible: HashSet<&str> = manifest
            .params
            .iter()
            .filter(|p| p.member_visible)
            .map(|p| p.key.as_str())
            .collect();
        profile.params.retain(|k, _| visible.contains(k.as_str()));
    }
    profile
}

/// Strip script bodies from a [`RunbookScript`] for non-admin-human callers.
#[must_use]
pub fn sanitize_runbook_for_caller(
    mut runbook: RunbookScript,
    user: &CurrentUser,
) -> RunbookScript {
    if !is_admin_human(user) {
        runbook.manifest = runbook.manifest.sanitized_for_member();
    }
    runbook
}

// ===========================================================================
// software_packs
// ===========================================================================

#[derive(FromRow)]
struct PackRow {
    id: String,
    slug: String,
    name: String,
    description: String,
    version: String,
    category: String,
    source: String,
    manifest_json: String,
    created_at: String,
    updated_at: String,
    profile_count: i64,
    machine_count: i64,
}

impl PackRow {
    fn into_pack(self, artifacts: Vec<PackArtifactInfo>) -> LabResult<SoftwarePack> {
        Ok(SoftwarePack {
            id: uuid(&self.id)?,
            slug: self.slug,
            name: self.name,
            description: self.description,
            version: self.version,
            category: self.category,
            source: dec(&self.source)?,
            manifest: from_json_text(&self.manifest_json)?,
            artifacts,
            profile_count: self.profile_count.max(0) as u32,
            machine_count: self.machine_count.max(0) as u32,
            created_at: parse_ts(&self.created_at)?,
            updated_at: parse_ts(&self.updated_at)?,
        })
    }

    fn into_summary(self) -> LabResult<SoftwarePackSummary> {
        let manifest: PackManifest = from_json_text(&self.manifest_json)?;
        Ok(SoftwarePackSummary {
            id: uuid(&self.id)?,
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
            created_at: parse_ts(&self.created_at)?,
            updated_at: parse_ts(&self.updated_at)?,
        })
    }
}

const PACK_SELECT: &str = "SELECT p.id, p.slug, p.name, p.description, p.version, p.category,
    p.source, p.manifest_json::text AS manifest_json, p.created_at, p.updated_at,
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
    .bind(id.to_string())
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
    let id = uuid(&row.id)?;
    let artifacts = list_pack_artifacts(db, id).await?;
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
    let ts = fmt_ts(now());
    let manifest_text = to_json_text(manifest)?;
    let res = sqlx::query(
        "INSERT INTO software_packs (id, slug, name, description, version, category, source,
                                     manifest_json, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::jsonb, $9, $9)",
    )
    .bind(id.to_string())
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.version)
    .bind(&manifest.category)
    .bind(enc(&source)?)
    .bind(manifest_text)
    .bind(&ts)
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
    let ts = fmt_ts(now());
    let manifest_text = to_json_text(manifest)?;
    let res = sqlx::query(
        "UPDATE software_packs
         SET slug = $2, name = $3, description = $4, version = $5, category = $6,
             manifest_json = $7::jsonb, updated_at = $8
         WHERE id = $1",
    )
    .bind(id.to_string())
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.version)
    .bind(&manifest.category)
    .bind(manifest_text)
    .bind(&ts)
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
            .bind(id.to_string())
            .fetch_all(db)
            .await
            .db()?;

    let res = sqlx::query("DELETE FROM software_packs WHERE id = $1")
        .bind(id.to_string())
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
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT id, slug FROM software_packs WHERE source = 'gitops'")
            .fetch_all(db)
            .await
            .db()?;
    let mut removed = Vec::new();
    for (id_str, slug) in rows {
        if keep_slugs_lower.contains(&slug.to_ascii_lowercase()) {
            continue;
        }
        match sqlx::query("DELETE FROM software_packs WHERE id = $1")
            .bind(&id_str)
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

// ===========================================================================
// pack_profiles & pack_profile_secrets
// ===========================================================================

#[derive(FromRow)]
struct ProfileRow {
    id: String,
    pack_id: String,
    pack_slug: String,
    name: String,
    params_json: String,
    help_overrides_json: String,
    os_overrides_json: String,
    created_at: String,
    updated_at: String,
    machine_count: i64,
}

const PROFILE_SELECT: &str = "SELECT pp.id, pp.pack_id, p.slug AS pack_slug, pp.name,
    pp.params_json::text AS params_json,
    pp.help_overrides_json::text AS help_overrides_json,
    pp.os_overrides_json::text AS os_overrides_json,
    pp.created_at, pp.updated_at,
    (SELECT COUNT(*) FROM machine_packs mp WHERE mp.profile_id = pp.id) AS machine_count
    FROM pack_profiles pp
    JOIN software_packs p ON p.id = pp.pack_id";

async fn hydrate_profile(db: &Db, row: ProfileRow) -> LabResult<PackProfile> {
    let id = uuid(&row.id)?;
    let secret_keys_set: Vec<String> = sqlx::query_scalar(
        "SELECT param_key FROM pack_profile_secrets WHERE profile_id = $1 ORDER BY param_key",
    )
    .bind(&row.id)
    .fetch_all(db)
    .await
    .db()?;
    let artifacts = list_profile_artifacts(db, id).await?;
    Ok(PackProfile {
        id,
        pack_id: uuid(&row.pack_id)?,
        pack_slug: row.pack_slug,
        name: row.name,
        params: from_json_text(&row.params_json)?,
        secret_keys_set,
        help_overrides: from_json_text(&row.help_overrides_json)?,
        os_overrides: from_json_text(&row.os_overrides_json)?,
        artifacts,
        machine_count: row.machine_count.max(0) as u32,
        created_at: parse_ts(&row.created_at)?,
        updated_at: parse_ts(&row.updated_at)?,
    })
}

pub async fn list_profiles(db: &Db, pack_id: Option<Uuid>) -> LabResult<Vec<PackProfile>> {
    let rows: Vec<ProfileRow> = match pack_id {
        Some(pid) => sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{PROFILE_SELECT} WHERE pp.pack_id = $1 ORDER BY LOWER(pp.name)"
        )))
        .bind(pid.to_string())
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
    .bind(id.to_string())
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
    let ts = fmt_ts(now());
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "INSERT INTO pack_profiles (id, pack_id, name, params_json, help_overrides_json,
                                    os_overrides_json, created_at, updated_at)
         VALUES ($1, $2, $3, $4::jsonb, $5::jsonb, $6::jsonb, $7, $7)",
    )
    .bind(id.to_string())
    .bind(pack_id.to_string())
    .bind(name)
    .bind(to_json_text(params)?)
    .bind(to_json_text(help_overrides)?)
    .bind(to_json_text(os_overrides)?)
    .bind(&ts)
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
        .bind(id.to_string())
        .bind(key)
        .bind(ct)
        .bind(&ts)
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
    let ts = fmt_ts(now());
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "UPDATE pack_profiles
         SET name = $2, params_json = $3::jsonb, help_overrides_json = $4::jsonb,
             os_overrides_json = $5::jsonb, updated_at = $6
         WHERE id = $1",
    )
    .bind(id.to_string())
    .bind(name)
    .bind(to_json_text(params)?)
    .bind(to_json_text(help_overrides)?)
    .bind(to_json_text(os_overrides)?)
    .bind(&ts)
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
            .bind(id.to_string())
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
                .bind(id.to_string())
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
                .bind(id.to_string())
                .bind(key)
                .bind(ct)
                .bind(&ts)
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
            .bind(id.to_string())
            .fetch_all(db)
            .await
            .db()?;

    let r = sqlx::query("DELETE FROM pack_profiles WHERE id = $1")
        .bind(id.to_string())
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
    .bind(profile_id.to_string())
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
    .bind(profile_id.to_string())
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
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT profile_id, param_key, ciphertext FROM pack_profile_secrets")
            .fetch_all(db)
            .await
            .db()?;
    let mut out = Vec::with_capacity(rows.len());
    for (pid, key, ct) in rows {
        if let Ok(id) = uuid(&pid) {
            out.push((id, key, ct));
        }
    }
    Ok(out)
}

pub async fn list_all_scrubbable_profile_param_values(
    db: &Db,
) -> LabResult<Vec<serde_json::Value>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.manifest_json::text, pp.params_json::text
         FROM pack_profiles pp
         JOIN software_packs p ON p.id = pp.pack_id",
    )
    .fetch_all(db)
    .await
    .db()?;
    let mut out = Vec::new();
    for (m_raw, p_raw) in rows {
        let Ok(manifest) = serde_json::from_str::<PackManifest>(&m_raw) else {
            continue;
        };
        let Ok(params) = serde_json::from_str::<BTreeMap<String, serde_json::Value>>(&p_raw) else {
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

// ===========================================================================
// pack_artifacts
// ===========================================================================

#[derive(FromRow)]
struct ArtifactRow {
    id: String,
    pack_id: String,
    profile_id: Option<String>,
    os: String,
    source: String,
    file_name: String,
    sha256: String,
    size_bytes: i64,
    download_url: Option<String>,
    fetched_at: String,
    created_at: String,
}

impl TryFrom<ArtifactRow> for PackArtifactInfo {
    type Error = LabError;
    fn try_from(r: ArtifactRow) -> LabResult<Self> {
        Ok(Self {
            id: uuid(&r.id)?,
            pack_id: uuid(&r.pack_id)?,
            profile_id: r.profile_id.as_deref().map(uuid).transpose()?,
            os: parse_os(&r.os)?,
            source: dec(&r.source)?,
            file_name: r.file_name,
            sha256: r.sha256,
            size_bytes: r.size_bytes.max(0) as u64,
            download_url: r.download_url,
            fetched_at: parse_ts(&r.fetched_at)?,
            created_at: parse_ts(&r.created_at)?,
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
    .bind(pack_id.to_string())
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter().map(PackArtifactInfo::try_from).collect()
}

pub async fn list_profile_artifacts(db: &Db, profile_id: Uuid) -> LabResult<Vec<PackArtifactInfo>> {
    let rows: Vec<ArtifactRow> =
        sqlx::query_as("SELECT * FROM pack_artifacts WHERE profile_id = $1 ORDER BY os")
            .bind(profile_id.to_string())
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
    .bind(pack_id.to_string())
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
            .bind(profile_id.to_string())
            .bind(os_db_str(os))
            .fetch_optional(db)
            .await
            .db()?;
    row.map(PackArtifactInfo::try_from).transpose()
}

pub async fn get_artifact_by_id(db: &Db, id: Uuid) -> LabResult<Option<PackArtifactInfo>> {
    let row: Option<ArtifactRow> = sqlx::query_as("SELECT * FROM pack_artifacts WHERE id = $1")
        .bind(id.to_string())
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
    let ts = fmt_ts(now());
    let id = Uuid::new_v4();
    let os_str = os_db_str(input.os);

    let old_sha: Option<String> = match input.profile_id {
        Some(pid) => sqlx::query_scalar(
            "SELECT sha256 FROM pack_artifacts WHERE profile_id = $1 AND os = $2",
        )
        .bind(pid.to_string())
        .bind(os_str)
        .fetch_optional(db)
        .await
        .db()?,
        None => sqlx::query_scalar(
            "SELECT sha256 FROM pack_artifacts WHERE pack_id = $1 AND profile_id IS NULL AND os = $2",
        )
        .bind(input.pack_id.to_string())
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
        .bind(id.to_string())
        .bind(input.pack_id.to_string())
        .bind(pid.to_string())
        .bind(os_str)
        .bind(enc(&input.source)?)
        .bind(&input.file_name)
        .bind(&input.sha256)
        .bind(input.size_bytes as i64)
        .bind(&input.download_url)
        .bind(&ts)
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
        .bind(id.to_string())
        .bind(input.pack_id.to_string())
        .bind(os_str)
        .bind(enc(&input.source)?)
        .bind(&input.file_name)
        .bind(&input.sha256)
        .bind(input.size_bytes as i64)
        .bind(&input.download_url)
        .bind(&ts)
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

// ===========================================================================
// machine_packs & machine_pack_steps
// ===========================================================================

#[derive(FromRow)]
struct MachinePackRow {
    machine_id: String,
    pack_id: String,
    pack_slug: String,
    pack_name: String,
    manifest_json: String,
    profile_id: Option<String>,
    profile_name: Option<String>,
    profile_os_overrides_json: Option<String>,
    machine_os: String,
    state: String,
    healthy: bool,
    deferred_start: bool,
    version: Option<String>,
    summary: Option<String>,
    health_json: Option<String>,
    options_json: String,
    installed_at: Option<String>,
    checked_at: Option<String>,
    logs_job_id: Option<String>,
    logs_collected_at: Option<String>,
    logs_size_bytes: Option<i64>,
    updated_at: String,
}

#[derive(FromRow)]
struct StepRow {
    step_index: i32,
    done_by_login: String,
    done_at: String,
}

const MACHINE_PACK_SELECT: &str = "SELECT mp.machine_id, mp.pack_id, p.slug AS pack_slug,
    p.name AS pack_name, p.manifest_json::text AS manifest_json,
    mp.profile_id, pp.name AS profile_name,
    pp.os_overrides_json::text AS profile_os_overrides_json,
    m.os AS machine_os,
    mp.state, mp.healthy, mp.deferred_start, mp.version, mp.summary,
    mp.health_json::text AS health_json,
    mp.options_json::text AS options_json,
    mp.installed_at, mp.checked_at,
    mp.logs_job_id, mp.logs_collected_at, mp.logs_size_bytes,
    mp.updated_at
    FROM machine_packs mp
    JOIN software_packs p ON p.id = mp.pack_id
    JOIN machines m ON m.id = mp.machine_id
    LEFT JOIN pack_profiles pp ON pp.id = mp.profile_id";

/// Resolve effective [`PackMode`] and guided step texts for `(manifest, profile_overrides, os)`.
pub fn effective_mode_and_steps(
    manifest: &PackManifest,
    os_overrides: Option<&PackOsOverrides>,
    os: OsFamily,
) -> (PackMode, Vec<String>) {
    let base = manifest.os.get(os);
    let ov = os_overrides.and_then(|o| o.get(os));
    let mode = ov
        .and_then(|o| o.mode)
        .or_else(|| base.map(|b| b.mode))
        .unwrap_or(PackMode::Off);
    let steps = ov
        .and_then(|o| o.guided_steps.clone())
        .or_else(|| base.and_then(|b| b.guided.as_ref().map(|g| g.steps.clone())))
        .unwrap_or_default();
    (mode, steps)
}

async fn clean_snapshot_pack_ids(db: &Db, machine_id: Uuid) -> LabResult<HashSet<Uuid>> {
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT packs_snapshot_json::text FROM snapshot_meta WHERE machine_id = $1 AND name = 'clean'",
    )
    .bind(machine_id.to_string())
    .fetch_optional(db)
    .await
    .db()?;
    let Some(raw) = raw else {
        return Ok(HashSet::new());
    };
    let entries: Vec<SnapshotPackState> = serde_json::from_str(&raw).unwrap_or_default();
    Ok(entries
        .into_iter()
        .filter(|e| matches!(e.state, HealthState::Installed | HealthState::Degraded))
        .map(|e| e.pack_id)
        .collect())
}

async fn hydrate_machine_pack_detail(
    db: &Db,
    row: MachinePackRow,
    clean_ids: &HashSet<Uuid>,
) -> LabResult<MachinePackDetail> {
    let machine_id = uuid(&row.machine_id)?;
    let pack_id = uuid(&row.pack_id)?;
    let os: OsFamily = dec(&row.machine_os)?;
    let manifest: PackManifest = from_json_text(&row.manifest_json)?;
    let overrides: Option<PackOsOverrides> = row
        .profile_os_overrides_json
        .as_deref()
        .map(from_json_text)
        .transpose()?;
    let (mode, step_texts) = effective_mode_and_steps(&manifest, overrides.as_ref(), os);

    let steps = if mode == PackMode::Guided && !step_texts.is_empty() {
        let done_rows: Vec<StepRow> = sqlx::query_as(
            "SELECT s.step_index, u.login AS done_by_login, s.done_at
             FROM machine_pack_steps s
             JOIN users u ON u.id = s.done_by
             WHERE s.machine_id = $1 AND s.pack_id = $2",
        )
        .bind(&row.machine_id)
        .bind(&row.pack_id)
        .fetch_all(db)
        .await
        .db()?;
        let mut by_idx: HashMap<i32, (String, OffsetDateTime)> = HashMap::new();
        for sr in done_rows {
            by_idx.insert(sr.step_index, (sr.done_by_login, parse_ts(&sr.done_at)?));
        }
        step_texts
            .into_iter()
            .enumerate()
            .map(|(i, text)| {
                let done_info = by_idx.get(&(i as i32));
                PackGuidedStepState {
                    index: i as u32,
                    text,
                    done: done_info.is_some(),
                    done_by: done_info.map(|(by, _)| by.clone()),
                    done_at: done_info.map(|(_, at)| *at),
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    let logs = match (row.logs_job_id, row.logs_collected_at, row.logs_size_bytes) {
        (Some(jid), Some(at), Some(bytes)) => {
            let job_id = uuid(&jid)?;
            Some(PackLogsInfo {
                job_id,
                size_bytes: bytes.max(0) as u64,
                collected_at: parse_ts(&at)?,
                download_url: format!("/api/machines/{machine_id}/packs/{pack_id}/logs/{job_id}"),
            })
        }
        _ => None,
    };

    Ok(MachinePackDetail {
        machine_id,
        pack_id,
        pack_slug: row.pack_slug,
        pack_name: row.pack_name,
        profile_id: row.profile_id.as_deref().map(uuid).transpose()?,
        profile_name: row.profile_name,
        os,
        mode,
        state: dec(&row.state)?,
        healthy: row.healthy,
        deferred_start: row.deferred_start,
        version: row.version,
        summary: row.summary,
        health: row.health_json.as_deref().map(from_json_text).transpose()?,
        options: from_json_text(&row.options_json)?,
        steps,
        installed_at: row.installed_at.as_deref().map(parse_ts).transpose()?,
        checked_at: row.checked_at.as_deref().map(parse_ts).transpose()?,
        logs,
        in_clean_snapshot: clean_ids.contains(&pack_id),
        updated_at: parse_ts(&row.updated_at)?,
    })
}

pub async fn list_machine_packs(db: &Db, machine_id: Uuid) -> LabResult<Vec<MachinePackDetail>> {
    let rows: Vec<MachinePackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{MACHINE_PACK_SELECT} WHERE mp.machine_id = $1 ORDER BY LOWER(p.name)"
    )))
    .bind(machine_id.to_string())
    .fetch_all(db)
    .await
    .db()?;
    let clean_ids = clean_snapshot_pack_ids(db, machine_id).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(hydrate_machine_pack_detail(db, row, &clean_ids).await?);
    }
    Ok(out)
}

pub async fn get_machine_pack(
    db: &Db,
    machine_id: Uuid,
    pack_id: Uuid,
) -> LabResult<Option<MachinePackDetail>> {
    let row: Option<MachinePackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{MACHINE_PACK_SELECT} WHERE mp.machine_id = $1 AND mp.pack_id = $2"
    )))
    .bind(machine_id.to_string())
    .bind(pack_id.to_string())
    .fetch_optional(db)
    .await
    .db()?;
    let Some(row) = row else {
        return Ok(None);
    };
    let clean_ids = clean_snapshot_pack_ids(db, machine_id).await?;
    Ok(Some(
        hydrate_machine_pack_detail(db, row, &clean_ids).await?,
    ))
}

#[derive(FromRow)]
struct MachinePackSummaryRow {
    machine_id: String,
    pack_id: String,
    pack_slug: String,
    pack_name: String,
    profile_id: Option<String>,
    profile_name: Option<String>,
    state: String,
    healthy: bool,
    deferred_start: bool,
    version: Option<String>,
    summary: Option<String>,
    checked_at: Option<String>,
}

impl TryFrom<MachinePackSummaryRow> for (Uuid, MachinePackSummary) {
    type Error = LabError;
    fn try_from(r: MachinePackSummaryRow) -> LabResult<Self> {
        Ok((
            uuid(&r.machine_id)?,
            MachinePackSummary {
                pack_id: uuid(&r.pack_id)?,
                pack_slug: r.pack_slug,
                pack_name: r.pack_name,
                profile_id: r.profile_id.as_deref().map(uuid).transpose()?,
                profile_name: r.profile_name,
                state: dec(&r.state)?,
                healthy: r.healthy,
                deferred_start: r.deferred_start,
                version: r.version,
                summary: r.summary,
                checked_at: r.checked_at.as_deref().map(parse_ts).transpose()?,
            },
        ))
    }
}

const MACHINE_PACK_SUMMARY_SELECT: &str = "SELECT mp.machine_id, mp.pack_id, p.slug AS pack_slug,
    p.name AS pack_name, mp.profile_id, pp.name AS profile_name,
    mp.state, mp.healthy, mp.deferred_start, mp.version, mp.summary, mp.checked_at
    FROM machine_packs mp
    JOIN software_packs p ON p.id = mp.pack_id
    LEFT JOIN pack_profiles pp ON pp.id = mp.profile_id";

pub async fn list_machine_pack_summaries(
    db: &Db,
    machine_id: Uuid,
) -> LabResult<Vec<MachinePackSummary>> {
    let rows: Vec<MachinePackSummaryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{MACHINE_PACK_SUMMARY_SELECT} WHERE mp.machine_id = $1 ORDER BY LOWER(p.name)"
    )))
    .bind(machine_id.to_string())
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(|r| Ok(<(Uuid, MachinePackSummary)>::try_from(r)?.1))
        .collect()
}

pub async fn list_all_machine_pack_summaries(
    db: &Db,
) -> LabResult<HashMap<Uuid, Vec<MachinePackSummary>>> {
    let rows: Vec<MachinePackSummaryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{MACHINE_PACK_SUMMARY_SELECT} ORDER BY LOWER(p.name)"
    )))
    .fetch_all(db)
    .await
    .db()?;
    let mut map: HashMap<Uuid, Vec<MachinePackSummary>> = HashMap::new();
    for r in rows {
        let (mid, summary) = <(Uuid, MachinePackSummary)>::try_from(r)?;
        map.entry(mid).or_default().push(summary);
    }
    Ok(map)
}

#[derive(Debug, Clone)]
pub struct UpsertMachinePack {
    pub machine_id: Uuid,
    pub pack_id: Uuid,
    pub profile_id: Option<Uuid>,
    pub state: HealthState,
    pub healthy: bool,
    pub deferred_start: bool,
    pub version: Option<String>,
    pub summary: Option<String>,
    pub health: Option<StructuredHealthResult>,
    pub options: BTreeMap<String, serde_json::Value>,
    pub installed_at: Option<OffsetDateTime>,
    pub checked_at: Option<OffsetDateTime>,
}

pub async fn upsert_machine_pack(db: &Db, row: &UpsertMachinePack) -> LabResult<()> {
    let ts = fmt_ts(now());
    let health_json = row.health.as_ref().map(to_json_text).transpose()?;
    let options_json = to_json_text(&row.options)?;
    sqlx::query(
        "INSERT INTO machine_packs (
             machine_id, pack_id, profile_id, state, healthy, deferred_start,
             version, summary, health_json, options_json, installed_at, checked_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9::jsonb, $10::jsonb, $11, $12, $13)
         ON CONFLICT (machine_id, pack_id)
         DO UPDATE SET
             profile_id = EXCLUDED.profile_id,
             state = EXCLUDED.state,
             healthy = EXCLUDED.healthy,
             deferred_start = EXCLUDED.deferred_start,
             version = EXCLUDED.version,
             summary = EXCLUDED.summary,
             health_json = EXCLUDED.health_json,
             options_json = EXCLUDED.options_json,
             installed_at = COALESCE(EXCLUDED.installed_at, machine_packs.installed_at),
             checked_at = COALESCE(EXCLUDED.checked_at, machine_packs.checked_at),
             updated_at = EXCLUDED.updated_at",
    )
    .bind(row.machine_id.to_string())
    .bind(row.pack_id.to_string())
    .bind(row.profile_id.map(|u| u.to_string()))
    .bind(enc(&row.state)?)
    .bind(row.healthy)
    .bind(row.deferred_start)
    .bind(&row.version)
    .bind(&row.summary)
    .bind(health_json)
    .bind(options_json)
    .bind(row.installed_at.map(fmt_ts))
    .bind(row.checked_at.map(fmt_ts))
    .bind(&ts)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

pub async fn set_machine_pack_logs(
    db: &Db,
    machine_id: Uuid,
    pack_id: Uuid,
    job_id: Uuid,
    size_bytes: u64,
) -> LabResult<Option<Uuid>> {
    let old: Option<Option<String>> = sqlx::query_scalar(
        "SELECT logs_job_id FROM machine_packs WHERE machine_id = $1 AND pack_id = $2",
    )
    .bind(machine_id.to_string())
    .bind(pack_id.to_string())
    .fetch_optional(db)
    .await
    .db()?;
    let ts = fmt_ts(now());
    sqlx::query(
        "INSERT INTO machine_packs (machine_id, pack_id, logs_job_id, logs_collected_at, logs_size_bytes, updated_at)
         VALUES ($1, $2, $3, $4, $5, $4)
         ON CONFLICT (machine_id, pack_id)
         DO UPDATE SET logs_job_id = EXCLUDED.logs_job_id,
                       logs_collected_at = EXCLUDED.logs_collected_at,
                       logs_size_bytes = EXCLUDED.logs_size_bytes,
                       updated_at = EXCLUDED.updated_at",
    )
    .bind(machine_id.to_string())
    .bind(pack_id.to_string())
    .bind(job_id.to_string())
    .bind(&ts)
    .bind(size_bytes as i64)
    .execute(db)
    .await
    .db()?;
    old.flatten().as_deref().map(uuid).transpose()
}

pub async fn clear_deferred_start_for_machine(db: &Db, machine_id: Uuid) -> LabResult<u64> {
    let ts = fmt_ts(now());
    let r = sqlx::query(
        "UPDATE machine_packs SET deferred_start = FALSE, updated_at = $2
         WHERE machine_id = $1 AND deferred_start = TRUE",
    )
    .bind(machine_id.to_string())
    .bind(&ts)
    .execute(db)
    .await
    .db()?;
    Ok(r.rows_affected())
}

/// On controller startup, mark any orphaned `installing` rows as `failed` while preserving
/// `before-<pack_slug>` safety snapshots (§9.3).
pub async fn fail_interrupted_pack_installs(db: &Db) -> LabResult<u64> {
    let ts = fmt_ts(now());
    let r = sqlx::query(
        "UPDATE machine_packs
         SET state = 'failed', healthy = FALSE,
             summary = 'Interrupted by a labd restart. Revert to before-<pack> or retry.',
             updated_at = $1
         WHERE state = 'installing'",
    )
    .bind(&ts)
    .execute(db)
    .await
    .db()?;
    Ok(r.rows_affected())
}

pub async fn set_guided_step(
    db: &Db,
    machine_id: Uuid,
    pack_id: Uuid,
    step_index: u32,
    done_by_user_id: Uuid,
    done: bool,
) -> LabResult<()> {
    if done {
        let ts = fmt_ts(now());
        sqlx::query(
            "INSERT INTO machine_pack_steps (machine_id, pack_id, step_index, done_by, done_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (machine_id, pack_id, step_index)
             DO UPDATE SET done_by = EXCLUDED.done_by, done_at = EXCLUDED.done_at",
        )
        .bind(machine_id.to_string())
        .bind(pack_id.to_string())
        .bind(step_index as i32)
        .bind(done_by_user_id.to_string())
        .bind(&ts)
        .execute(db)
        .await
        .db()?;
    } else {
        sqlx::query(
            "DELETE FROM machine_pack_steps
             WHERE machine_id = $1 AND pack_id = $2 AND step_index = $3",
        )
        .bind(machine_id.to_string())
        .bind(pack_id.to_string())
        .bind(step_index as i32)
        .execute(db)
        .await
        .db()?;
    }
    Ok(())
}

pub async fn clear_guided_steps(db: &Db, machine_id: Uuid, pack_id: Uuid) -> LabResult<()> {
    sqlx::query("DELETE FROM machine_pack_steps WHERE machine_id = $1 AND pack_id = $2")
        .bind(machine_id.to_string())
        .bind(pack_id.to_string())
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn count_guided_steps_done(db: &Db, machine_id: Uuid, pack_id: Uuid) -> LabResult<usize> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM machine_pack_steps WHERE machine_id = $1 AND pack_id = $2",
    )
    .bind(machine_id.to_string())
    .bind(pack_id.to_string())
    .fetch_one(db)
    .await
    .db()?;
    Ok(n.max(0) as usize)
}

/// Capture the current pack states of `machine_id` for `snapshot_meta.packs_snapshot_json`.
pub async fn snapshot_packs_for_machine(
    db: &Db,
    machine_id: Uuid,
) -> LabResult<Vec<SnapshotPackState>> {
    #[derive(FromRow)]
    struct Row {
        pack_id: String,
        profile_id: Option<String>,
        state: String,
        healthy: bool,
        deferred_start: bool,
        version: Option<String>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT pack_id, profile_id, state, healthy, deferred_start, version
         FROM machine_packs WHERE machine_id = $1 ORDER BY pack_id",
    )
    .bind(machine_id.to_string())
    .fetch_all(db)
    .await
    .db()?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let state: HealthState = dec(&r.state)?;
        let normalized = match state {
            HealthState::Installing => HealthState::NotInstalled,
            other => other,
        };
        out.push(SnapshotPackState {
            pack_id: uuid(&r.pack_id)?,
            profile_id: r.profile_id.as_deref().map(uuid).transpose()?,
            state: normalized,
            healthy: r.healthy && normalized == HealthState::Installed,
            deferred_start: r.deferred_start && normalized == HealthState::Installed,
            version: if normalized == HealthState::NotInstalled {
                None
            } else {
                r.version
            },
        });
    }
    Ok(out)
}

/// Restore `machine_packs` (and clear guided ticks for absent packs) after reverting to a snapshot.
pub async fn restore_packs_from_snapshot(
    db: &Db,
    machine_id: Uuid,
    snap_name: &str,
    recorded: Option<Vec<SnapshotPackState>>,
) -> LabResult<()> {
    let ts = fmt_ts(now());
    let mut tx = db.begin().await.db()?;

    match recorded {
        Some(entries) => {
            let mut present_pack_ids = BTreeSet::new();
            for entry in &entries {
                let normalized = match entry.state {
                    HealthState::Installing => HealthState::NotInstalled,
                    other => other,
                };
                if normalized != HealthState::NotInstalled {
                    present_pack_ids.insert(entry.pack_id.to_string());
                }
                // Check pack still exists before upserting.
                let pack_exists: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM software_packs WHERE id = $1)")
                        .bind(entry.pack_id.to_string())
                        .fetch_one(&mut *tx)
                        .await
                        .db()?;
                if !pack_exists {
                    continue;
                }
                let profile_id = if let Some(pid) = entry.profile_id {
                    let exists: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM pack_profiles WHERE id = $1)",
                    )
                    .bind(pid.to_string())
                    .fetch_one(&mut *tx)
                    .await
                    .db()?;
                    exists.then(|| pid.to_string())
                } else {
                    None
                };
                sqlx::query(
                    "INSERT INTO machine_packs (
                         machine_id, pack_id, profile_id, state, healthy, deferred_start,
                         version, summary, health_json, updated_at
                     )
                     VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, NULL, $8)
                     ON CONFLICT (machine_id, pack_id)
                     DO UPDATE SET
                         profile_id = EXCLUDED.profile_id,
                         state = EXCLUDED.state,
                         healthy = EXCLUDED.healthy,
                         deferred_start = EXCLUDED.deferred_start,
                         version = EXCLUDED.version,
                         summary = NULL,
                         health_json = NULL,
                         updated_at = EXCLUDED.updated_at",
                )
                .bind(machine_id.to_string())
                .bind(entry.pack_id.to_string())
                .bind(profile_id)
                .bind(enc(&normalized)?)
                .bind(entry.healthy && normalized == HealthState::Installed)
                .bind(entry.deferred_start && normalized == HealthState::Installed)
                .bind(if normalized == HealthState::NotInstalled {
                    None
                } else {
                    entry.version.clone()
                })
                .bind(&ts)
                .execute(&mut *tx)
                .await
                .db()?;
            }

            // Any pack currently recorded on the machine that is absent from the snapshot resets to not_installed.
            let existing_ids: Vec<String> =
                sqlx::query_scalar("SELECT pack_id FROM machine_packs WHERE machine_id = $1")
                    .bind(machine_id.to_string())
                    .fetch_all(&mut *tx)
                    .await
                    .db()?;
            for pid in existing_ids {
                if !present_pack_ids.contains(&pid) {
                    sqlx::query(
                        "UPDATE machine_packs
                         SET state = 'not_installed', healthy = FALSE, deferred_start = FALSE,
                             version = NULL, summary = NULL, health_json = NULL, updated_at = $3
                         WHERE machine_id = $1 AND pack_id = $2",
                    )
                    .bind(machine_id.to_string())
                    .bind(&pid)
                    .bind(&ts)
                    .execute(&mut *tx)
                    .await
                    .db()?;
                    sqlx::query(
                        "DELETE FROM machine_pack_steps WHERE machine_id = $1 AND pack_id = $2",
                    )
                    .bind(machine_id.to_string())
                    .bind(&pid)
                    .execute(&mut *tx)
                    .await
                    .db()?;
                }
            }
        }
        None => {
            // Legacy/untagged snapshot (not in snapshot_meta):
            // `clean` resets all packs to not_installed; `before-<slug>` resets that slug's pack.
            if snap_name == crate::services::machines::CLEAN_SNAPSHOT {
                sqlx::query(
                    "UPDATE machine_packs
                     SET state = 'not_installed', healthy = FALSE, deferred_start = FALSE,
                         version = NULL, summary = NULL, health_json = NULL, updated_at = $2
                     WHERE machine_id = $1",
                )
                .bind(machine_id.to_string())
                .bind(&ts)
                .execute(&mut *tx)
                .await
                .db()?;
                sqlx::query("DELETE FROM machine_pack_steps WHERE machine_id = $1")
                    .bind(machine_id.to_string())
                    .execute(&mut *tx)
                    .await
                    .db()?;
            } else if let Some(slug) = snap_name.strip_prefix("before-")
                && let Some(pid) = sqlx::query_scalar::<_, String>(
                    "SELECT id FROM software_packs WHERE LOWER(slug) = LOWER($1)",
                )
                .bind(slug)
                .fetch_optional(&mut *tx)
                .await
                .db()?
            {
                sqlx::query(
                    "UPDATE machine_packs
                     SET state = 'not_installed', healthy = FALSE, deferred_start = FALSE,
                         version = NULL, summary = NULL, health_json = NULL, updated_at = $3
                     WHERE machine_id = $1 AND pack_id = $2",
                )
                .bind(machine_id.to_string())
                .bind(&pid)
                .bind(&ts)
                .execute(&mut *tx)
                .await
                .db()?;
                sqlx::query(
                    "DELETE FROM machine_pack_steps WHERE machine_id = $1 AND pack_id = $2",
                )
                .bind(machine_id.to_string())
                .bind(&pid)
                .execute(&mut *tx)
                .await
                .db()?;
            }
        }
    }

    tx.commit().await.db()?;
    Ok(())
}

/// Copy `machine_packs` rows from a source machine (or a named snapshot of it) to a forked child,
/// normalizing transient `installing` states to `not_installed`.
pub async fn copy_packs_for_clone(
    db: &Db,
    source_machine_id: Uuid,
    source_snapshot: Option<&str>,
    child_machine_id: Uuid,
) -> LabResult<()> {
    let states = if let Some(snap) = source_snapshot {
        match crate::db::snapshot_packs(db, source_machine_id, snap).await? {
            Some(list) => list,
            None => snapshot_packs_for_machine(db, source_machine_id).await?,
        }
    } else {
        snapshot_packs_for_machine(db, source_machine_id).await?
    };

    for s in states {
        if s.state == HealthState::NotInstalled {
            continue;
        }
        let pack_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM software_packs WHERE id = $1)")
                .bind(s.pack_id.to_string())
                .fetch_one(db)
                .await
                .db()?;
        if !pack_exists {
            continue;
        }
        upsert_machine_pack(
            db,
            &UpsertMachinePack {
                machine_id: child_machine_id,
                pack_id: s.pack_id,
                profile_id: s.profile_id,
                state: s.state,
                healthy: s.healthy,
                deferred_start: s.deferred_start,
                version: s.version,
                summary: None,
                health: None,
                options: BTreeMap::new(),
                installed_at: Some(now()),
                checked_at: None,
            },
        )
        .await?;
    }
    Ok(())
}

// ===========================================================================
// runbook_scripts & runbook_secrets
// ===========================================================================

#[derive(FromRow)]
struct RunbookRow {
    id: String,
    slug: String,
    name: String,
    description: String,
    category: String,
    source: String,
    manifest_json: String,
    created_at: String,
    updated_at: String,
}

const RUNBOOK_SELECT: &str = "SELECT id, slug, name, description, category, source,
    manifest_json::text AS manifest_json, created_at, updated_at
    FROM runbook_scripts";

async fn hydrate_runbook(db: &Db, row: RunbookRow) -> LabResult<RunbookScript> {
    let id = uuid(&row.id)?;
    let secret_keys_set: Vec<String> = sqlx::query_scalar(
        "SELECT param_key FROM runbook_secrets WHERE script_id = $1 ORDER BY param_key",
    )
    .bind(&row.id)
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
        manifest: from_json_text(&row.manifest_json)?,
        secret_keys_set,
        created_at: parse_ts(&row.created_at)?,
        updated_at: parse_ts(&row.updated_at)?,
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
    .bind(id.to_string())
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
    let ts = fmt_ts(now());
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "INSERT INTO runbook_scripts (id, slug, name, description, category, source,
                                      manifest_json, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7::jsonb, $8, $8)",
    )
    .bind(id.to_string())
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.category)
    .bind(enc(&source)?)
    .bind(to_json_text(manifest)?)
    .bind(&ts)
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
        .bind(id.to_string())
        .bind(key)
        .bind(ct)
        .bind(&ts)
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
    let ts = fmt_ts(now());
    let mut tx = db.begin().await.db()?;

    let res = sqlx::query(
        "UPDATE runbook_scripts
         SET slug = $2, name = $3, description = $4, category = $5,
             manifest_json = $6::jsonb, updated_at = $7
         WHERE id = $1",
    )
    .bind(id.to_string())
    .bind(&manifest.slug)
    .bind(&manifest.name)
    .bind(&manifest.description)
    .bind(&manifest.category)
    .bind(to_json_text(manifest)?)
    .bind(&ts)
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
            .bind(id.to_string())
            .bind(key)
            .execute(&mut *tx)
            .await
            .db()?;
    }

    if let Some(map) = secrets {
        for (key, plain) in map {
            if plain.is_empty() {
                sqlx::query("DELETE FROM runbook_secrets WHERE script_id = $1 AND param_key = $2")
                    .bind(id.to_string())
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
                .bind(id.to_string())
                .bind(key)
                .bind(ct)
                .bind(&ts)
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
        .bind(id.to_string())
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
            .bind(script_id.to_string())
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
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT script_id, param_key, ciphertext FROM runbook_secrets")
            .fetch_all(db)
            .await
            .db()?;
    let mut out = Vec::with_capacity(rows.len());
    for (sid, key, ct) in rows {
        if let Ok(id) = uuid(&sid) {
            out.push((id, key, ct));
        }
    }
    Ok(out)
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
        let ts = fmt_ts(now());
        sqlx::query(
            "UPDATE runbook_scripts
             SET slug = $2, name = $3, description = $4, category = $5,
                 manifest_json = $6::jsonb, updated_at = $7
             WHERE id = $1",
        )
        .bind(existing.id.to_string())
        .bind(&manifest.slug)
        .bind(&manifest.name)
        .bind(&manifest.description)
        .bind(&manifest.category)
        .bind(to_json_text(manifest)?)
        .bind(&ts)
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
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT id, slug FROM runbook_scripts WHERE source = 'gitops'")
            .fetch_all(db)
            .await
            .db()?;
    let mut removed = Vec::new();
    for (id_str, slug) in rows {
        if keep_slugs_lower.contains(&slug.to_ascii_lowercase()) {
            continue;
        }
        sqlx::query("DELETE FROM runbook_scripts WHERE id = $1")
            .bind(&id_str)
            .execute(db)
            .await
            .db()?;
        removed.push(slug);
    }
    Ok(removed)
}
