//! PostgreSQL access for the image library (`images`) and per-machine guest details
//! (`machine_guest`).

use lab_core::{
    BakedPackInfo, BaseImageBootMode, CustomImageInfo, CustomIsoInfo, Image, ImageKind, ImageState,
    LabError, LabResult, MachineHardwareConfig, OsFamily,
};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::db::{Db, enc, now};
use crate::error::internal;
use crate::secrets::{SecretBox, guest_password_purpose};

fn dec<T: serde::de::DeserializeOwned>(s: &str) -> LabResult<T> {
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .map_err(|e| LabError::Other(format!("bad enum value {s:?} in database: {e}").into()))
}

/// An image row plus columns the API type doesn't expose.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageRecord {
    pub image: Image,
    pub source_url: Option<String>,
    pub built_from: Option<Uuid>,
}

#[derive(FromRow)]
struct ImageRow {
    id: Uuid,
    catalog_id: String,
    kind: String,
    name: String,
    path: String,
    managed: bool,
    state: String,
    size_bytes: Option<i64>,
    sha256: Option<String>,
    source_url: Option<String>,
    built_from: Option<Uuid>,
    job_id: Option<Uuid>,
    error: Option<String>,
    created_at: OffsetDateTime,
    used_by: i64,
    custom: bool,
    description: Option<String>,
    os: Option<String>,
    created_by: Option<Uuid>,
    created_by_login: Option<String>,
    source_machine_id: Option<Uuid>,
    source_machine_name: Option<String>,
    disk_gib: Option<i64>,
    baked_packs_json: Json<Vec<BakedPackInfo>>,
    boot_mode: String,
    hardware_json: Option<serde_json::Value>,
    required_node_labels: Json<Vec<String>>,
    #[sqlx(default)]
    used_by_machines: Option<String>,
    #[sqlx(default)]
    used_by_images: Option<String>,
}

/// `SELECT` of every image column plus `used_by`, followed by `$rest` (static SQL).
macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT i.id, i.catalog_id, i.kind, i.name, i.path, i.managed, i.state,
                i.size_bytes, i.sha256, i.source_url, i.built_from, i.job_id, i.error,
                i.created_at, i.custom, i.description, i.os, i.created_by,
                i.source_machine_id, i.source_machine_name, i.disk_gib,
                i.baked_packs_json, i.boot_mode, i.hardware_json, i.required_node_labels,
                (SELECT u.login FROM users u WHERE u.id = i.created_by) AS created_by_login,
                (SELECT COUNT(*) FROM (
                    SELECT g.machine_id AS mid FROM machine_guest g WHERE g.image_id = i.id
                    UNION
                    SELECT m.id AS mid FROM machines m WHERE m.base_image_id = i.id
                    UNION
                    SELECT mm.machine_id AS mid FROM machine_media mm WHERE mm.image_id = i.id
                ) used_m)
              + (SELECT COUNT(*) FROM images x
                 WHERE x.state != 'failed'
                   AND (x.built_from = i.id
                        OR EXISTS (SELECT 1 FROM image_build_inputs b
                                   WHERE b.image_id = x.id AND b.source_image_id = i.id))) AS used_by,
                (SELECT string_agg(m.name, chr(10)) FROM machines m
                 WHERE m.id IN (
                    SELECT g.machine_id FROM machine_guest g WHERE g.image_id = i.id
                    UNION
                    SELECT m2.id FROM machines m2 WHERE m2.base_image_id = i.id
                    UNION
                    SELECT mm.machine_id FROM machine_media mm WHERE mm.image_id = i.id
                 )) AS used_by_machines,
                (SELECT string_agg(x.name, chr(10)) FROM images x
                 WHERE x.state != 'failed'
                   AND (x.built_from = i.id
                        OR EXISTS (SELECT 1 FROM image_build_inputs b
                                   WHERE b.image_id = x.id AND b.source_image_id = i.id)))
                  AS used_by_images
             FROM images i ",
            $rest
        )
    };
}

impl ImageRow {
    fn custom_info(
        &self,
        kind: ImageKind,
    ) -> LabResult<(Option<CustomImageInfo>, Option<CustomIsoInfo>)> {
        if !self.custom {
            return Ok((None, None));
        }
        let os = self
            .os
            .as_deref()
            .map(dec)
            .transpose()?
            .unwrap_or(OsFamily::Windows);
        match kind {
            ImageKind::Golden => Ok((
                Some(CustomImageInfo {
                    description: self.description.clone().unwrap_or_default(),
                    os,
                    created_by: self.created_by.unwrap_or_default(),
                    created_by_login: self.created_by_login.clone().unwrap_or_default(),
                    source_machine_id: self.source_machine_id.unwrap_or_default(),
                    source_machine_name: self.source_machine_name.clone().unwrap_or_default(),
                    disk_gib: self.disk_gib.unwrap_or(0).max(0) as u64,
                    boot_mode: dec(&self.boot_mode).unwrap_or_default(),
                    hardware: self
                        .hardware_json
                        .clone()
                        .and_then(|v| serde_json::from_value(v).ok()),
                }),
                None,
            )),
            ImageKind::Iso => Ok((
                None,
                Some(CustomIsoInfo {
                    description: self.description.clone().unwrap_or_default(),
                    os,
                    created_by: self.created_by.unwrap_or_default(),
                    created_by_login: self.created_by_login.clone().unwrap_or_default(),
                }),
            )),
        }
    }

    fn into_record(self) -> LabResult<ImageRecord> {
        let kind: ImageKind = dec(&self.kind)?;
        let (custom, custom_iso) = self.custom_info(kind)?;
        Ok(ImageRecord {
            image: Image {
                id: self.id,
                catalog_id: self.catalog_id,
                kind,
                name: self.name,
                path: self.path,
                state: dec(&self.state)?,
                size_bytes: self.size_bytes.map(|s| s.max(0) as u64),
                sha256: self.sha256,
                managed: self.managed,
                used_by: self.used_by.max(0) as u32,
                used_by_names: {
                    let mut v: Vec<String> = [&self.used_by_machines, &self.used_by_images]
                        .into_iter()
                        .flatten()
                        .flat_map(|s| s.lines().map(str::to_owned))
                        .collect();
                    v.sort();
                    v
                },
                job_id: self.job_id,
                error: self.error,
                created_at: self.created_at,
                custom,
                custom_iso,
                baked_packs: self.baked_packs_json.0,
                required_node_labels: self.required_node_labels.0,
            },
            source_url: self.source_url,
            built_from: self.built_from,
        })
    }
}

pub async fn insert_image(db: &Db, r: &ImageRecord) -> LabResult<()> {
    insert_image_with_inputs(db, r, &[]).await
}

/// Insert an image row and persist all source image IDs it was built from in
/// `image_build_inputs` (including `r.built_from` when set, deduplicated).
pub async fn insert_image_with_inputs(
    db: &Db,
    r: &ImageRecord,
    build_inputs: &[Uuid],
) -> LabResult<()> {
    let i = &r.image;
    let c = i.custom.as_ref();
    let ci = i.custom_iso.as_ref();
    let is_custom = c.is_some() || ci.is_some();
    let description = c
        .map(|x| x.description.clone())
        .or_else(|| ci.map(|x| x.description.clone()));
    let os = c
        .map(|x| enc(&x.os))
        .or_else(|| ci.map(|x| enc(&x.os)))
        .transpose()?;
    let created_by = c.map(|x| x.created_by).or_else(|| ci.map(|x| x.created_by));
    let boot_mode = c.map_or(BaseImageBootMode::Generalized, |x| x.boot_mode);
    let hardware: Option<Json<&MachineHardwareConfig>> =
        c.and_then(|x| x.hardware.as_ref()).map(Json);
    let mut tx = db.begin().await.map_err(internal)?;
    sqlx::query(
        "INSERT INTO images (id, catalog_id, kind, name, path, managed, state, size_bytes, sha256,
                             source_url, built_from, job_id, error, created_at,
                             custom, description, os, created_by, source_machine_id,
                             source_machine_name, disk_gib, baked_packs_json, boot_mode, hardware_json,
                             required_node_labels)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                 $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25)",
    )
    .bind(i.id)
    .bind(&i.catalog_id)
    .bind(enc(&i.kind)?)
    .bind(&i.name)
    .bind(&i.path)
    .bind(i.managed)
    .bind(enc(&i.state)?)
    .bind(i.size_bytes.map(|s| s as i64))
    .bind(&i.sha256)
    .bind(&r.source_url)
    .bind(r.built_from)
    .bind(i.job_id)
    .bind(&i.error)
    .bind(i.created_at)
    .bind(is_custom)
    .bind(description)
    .bind(os)
    .bind(created_by)
    .bind(c.map(|c| c.source_machine_id))
    .bind(c.map(|c| c.source_machine_name.clone()))
    .bind(c.map(|c| c.disk_gib as i64))
    .bind(Json(&i.baked_packs))
    .bind(enc(&boot_mode)?)
    .bind(hardware)
    .bind(Json(&i.required_node_labels))
    .execute(&mut *tx)
    .await
    .map_err(internal)?;

    let mut inputs: Vec<Uuid> =
        Vec::with_capacity(build_inputs.len() + usize::from(r.built_from.is_some()));
    if let Some(primary) = r.built_from {
        inputs.push(primary);
    }
    for &src in build_inputs {
        if !inputs.contains(&src) {
            inputs.push(src);
        }
    }
    for src in inputs {
        sqlx::query(
            "INSERT INTO image_build_inputs (image_id, source_image_id)
             VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(i.id)
        .bind(src)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(())
}

/// All source image IDs recorded for `image_id` in `image_build_inputs` or `images.built_from`,
/// deduplicated and sorted.
pub async fn list_image_build_inputs(db: &Db, image_id: Uuid) -> LabResult<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT source_image_id FROM image_build_inputs WHERE image_id = $1
         UNION
         SELECT built_from FROM images WHERE id = $1 AND built_from IS NOT NULL
         ORDER BY 1",
    )
    .bind(image_id)
    .fetch_all(db)
    .await
    .map_err(internal)
}

/// Persist the `baked_packs_json` captured during `MakeImage`.
pub async fn set_image_baked_packs(
    db: &Db,
    id: Uuid,
    baked_packs: &[BakedPackInfo],
) -> LabResult<()> {
    sqlx::query("UPDATE images SET baked_packs_json = $2 WHERE id = $1")
        .bind(id)
        .bind(Json(baked_packs))
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
}

/// Rename a custom image or custom ISO and/or change its description, OS family, or required node labels.
pub async fn update_custom_image(
    db: &Db,
    id: Uuid,
    name: Option<&str>,
    description: Option<&str>,
    os: Option<OsFamily>,
    required_node_labels: Option<&[String]>,
) -> LabResult<()> {
    let os_str = os.map(|o| enc(&o)).transpose()?;
    sqlx::query(
        "UPDATE images
         SET name = COALESCE($2, name),
             description = COALESCE($3, description),
             os = COALESCE($4, os),
             required_node_labels = COALESCE($5, required_node_labels)
         WHERE id = $1 AND custom = TRUE",
    )
    .bind(id)
    .bind(name)
    .bind(description)
    .bind(os_str)
    .bind(required_node_labels.map(Json))
    .execute(db)
    .await
    .map_err(internal)?;
    Ok(())
}

/// Update `required_node_labels` on any image (catalog or custom).
pub async fn update_image_required_node_labels(
    db: &Db,
    id: Uuid,
    required_node_labels: &[String],
) -> LabResult<()> {
    sqlx::query("UPDATE images SET required_node_labels = $2 WHERE id = $1")
        .bind(id)
        .bind(Json(required_node_labels))
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
}

/// A custom image of `kind` (any state) with this name, case-insensitively, other than `except`.
pub async fn custom_name_taken(
    db: &Db,
    kind: ImageKind,
    name: &str,
    except: Option<Uuid>,
) -> LabResult<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM images
         WHERE custom = TRUE AND kind = $1 AND LOWER(name) = LOWER($2)
           AND ($3::uuid IS NULL OR id != $3)",
    )
    .bind(enc(&kind)?)
    .bind(name)
    .bind(except)
    .fetch_one(db)
    .await
    .map_err(internal)?;
    Ok(n > 0)
}

pub async fn list_images(db: &Db) -> LabResult<Vec<ImageRecord>> {
    let rows: Vec<ImageRow> = sqlx::query_as(select!("ORDER BY i.created_at"))
        .fetch_all(db)
        .await
        .map_err(internal)?;
    rows.into_iter().map(ImageRow::into_record).collect()
}

pub async fn get_image(db: &Db, id: Uuid) -> LabResult<Option<ImageRecord>> {
    let row: Option<ImageRow> = sqlx::query_as(select!("WHERE i.id = $1"))
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(internal)?;
    row.map(ImageRow::into_record).transpose()
}

/// Newest image of `kind` for `catalog_id` in `state` (if any).
pub async fn find_image(
    db: &Db,
    catalog_id: &str,
    kind: ImageKind,
    state: ImageState,
) -> LabResult<Option<ImageRecord>> {
    let row: Option<ImageRow> = sqlx::query_as(select!(
        "WHERE i.catalog_id = $1 AND i.kind = $2 AND i.state = $3 AND i.custom = FALSE
         ORDER BY i.created_at DESC LIMIT 1"
    ))
    .bind(catalog_id)
    .bind(enc(&kind)?)
    .bind(enc(&state)?)
    .fetch_optional(db)
    .await
    .map_err(internal)?;
    row.map(ImageRow::into_record).transpose()
}

/// Look up a `ready` image (catalog or custom, golden or ISO) by its lowercase hex SHA-256 digest.
pub async fn find_ready_image_by_sha256(db: &Db, sha256: &str) -> LabResult<Option<ImageRecord>> {
    let row: Option<ImageRow> = sqlx::query_as(select!(
        "WHERE LOWER(i.sha256) = LOWER($1) AND i.state = 'ready'
         ORDER BY i.created_at DESC LIMIT 1"
    ))
    .bind(sha256)
    .fetch_optional(db)
    .await
    .map_err(internal)?;
    row.map(ImageRow::into_record).transpose()
}

/// Finish (or fail) a pending image.
pub async fn set_image_result(
    db: &Db,
    id: Uuid,
    state: ImageState,
    size_bytes: Option<u64>,
    sha256: Option<&str>,
    error: Option<&str>,
) -> LabResult<()> {
    sqlx::query(
        "UPDATE images SET state = $2, size_bytes = COALESCE($3, size_bytes),
                           sha256 = COALESCE($4, sha256), error = $5
         WHERE id = $1",
    )
    .bind(id)
    .bind(enc(&state)?)
    .bind(size_bytes.map(|s| s as i64))
    .bind(sha256)
    .bind(error)
    .execute(db)
    .await
    .map_err(internal)?;
    Ok(())
}

pub async fn set_image_path(db: &Db, id: Uuid, path: &str) -> LabResult<()> {
    sqlx::query("UPDATE images SET path = $2 WHERE id = $1")
        .bind(id)
        .bind(path)
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
}

pub async fn set_image_job(db: &Db, id: Uuid, job: Uuid) -> LabResult<()> {
    sqlx::query("UPDATE images SET job_id = $2 WHERE id = $1")
        .bind(id)
        .bind(job)
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
}

pub async fn delete_image(db: &Db, id: Uuid) -> LabResult<()> {
    sqlx::query("DELETE FROM images WHERE id = $1")
        .bind(id)
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
}

/// Outcome of a transactional checked image deletion.
pub struct DeletedImage {
    pub image: Image,
    /// `true` if another remaining `images` row still references the same local `path`.
    pub path_still_referenced: bool,
    /// `true` if another remaining `images` row still references the same R2 object key or
    /// content-addressed `(kind, sha256)`.
    pub r2_still_referenced: bool,
    /// `true` if any remaining `images` row still references the same `sha256` digest
    /// (across any kind/path), meaning worker node caches must retain the cached file.
    pub sha256_still_referenced: bool,
    /// Canonical R2 object key for this image, if computable.
    pub r2_key: Option<String>,
}

/// Atomically lock the image row (`FOR UPDATE OF i`), verify it is not `Pending` and has zero
/// dependent machines or non-failed child images, compute remaining shared-path / shared-R2-key
/// references, run `pre_delete_check`, and `DELETE FROM images WHERE id = $1` inside a single
/// PostgreSQL transaction.
pub async fn delete_image_checked(
    db: &Db,
    id: Uuid,
    pre_delete_check: impl FnOnce(&Image, bool) -> LabResult<()>,
) -> LabResult<DeletedImage> {
    let mut tx = db.begin().await.map_err(internal)?;

    let row: Option<ImageRow> = sqlx::query_as(select!("WHERE i.id = $1 FOR UPDATE OF i"))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;
    let img = row
        .ok_or_else(|| LabError::not_found("That image"))?
        .into_record()?
        .image;

    if img.state == ImageState::Pending {
        return Err(LabError::conflict(
            format!("{} is still being downloaded, checked or built", img.name),
            Some("Cancel its job first, or wait for it to finish."),
        ));
    }

    let machines = machines_using_on(&mut *tx, id).await?;
    if !machines.is_empty() {
        return Err(LabError::conflict(
            format!(
                "{} is the base of {} machine(s): {}",
                img.name,
                machines.len(),
                machines.join(", ")
            ),
            Some("Machines are linked clones of their base image. Delete those machines first."),
        ));
    }

    let mounted = machines_mounting_media_on(&mut *tx, id).await?;
    if !mounted.is_empty() {
        return Err(LabError::conflict(
            format!(
                "{} is mounted on {} machine(s): {}",
                img.name,
                mounted.len(),
                mounted.join(", ")
            ),
            Some("Eject it from those machines first."),
        ));
    }

    let goldens = images_built_from_on(&mut *tx, id).await?;
    if !goldens.is_empty() {
        return Err(LabError::conflict(
            format!(
                "{} was used to build {} base image(s): {}",
                img.name,
                goldens.len(),
                goldens.join(", ")
            ),
            Some("Delete those base images first."),
        ));
    }

    let r2_key = if crate::artifacts::is_valid_r2_image_key(&img.path) {
        Some(img.path.clone())
    } else {
        img.sha256.as_deref().and_then(|sha| match img.kind {
            ImageKind::Golden => crate::artifacts::golden_key(sha).ok(),
            ImageKind::Iso => crate::artifacts::iso_key(sha).ok(),
        })
    };

    let path_still_referenced: bool = if img.path.is_empty() {
        false
    } else {
        sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM images WHERE id != $1 AND path != '' AND path = $2
            )",
        )
        .bind(id)
        .bind(&img.path)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?
    };

    let r2_still_referenced: bool = if r2_key.is_none() && img.sha256.is_none() {
        false
    } else {
        sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM images
                WHERE id != $1
                  AND (
                      ($2::text IS NOT NULL AND path = $2)
                      OR ($3::text IS NOT NULL AND kind = $4 AND LOWER(sha256) = LOWER($3))
                  )
            )",
        )
        .bind(id)
        .bind(r2_key.as_deref())
        .bind(img.sha256.as_deref())
        .bind(enc(&img.kind)?)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?
    };

    let sha256_still_referenced: bool = match img.sha256.as_deref() {
        Some(sha) if !sha.is_empty() => sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM images
                WHERE id != $1
                  AND sha256 IS NOT NULL
                  AND LOWER(sha256) = LOWER($2)
            )",
        )
        .bind(id)
        .bind(sha)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?,
        _ => false,
    };

    pre_delete_check(&img, path_still_referenced)?;

    sqlx::query("DELETE FROM images WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;

    tx.commit().await.map_err(internal)?;

    Ok(DeletedImage {
        image: img,
        path_still_referenced,
        r2_still_referenced,
        sha256_still_referenced,
        r2_key,
    })
}

/// After a restart nothing is downloading or building any more.
pub async fn fail_interrupted_images(db: &Db) -> LabResult<u64> {
    let res = sqlx::query(
        "UPDATE images SET state = 'failed',
                error = 'Interrupted by a labd restart. Delete it and try again.'
         WHERE state = 'pending'",
    )
    .execute(db)
    .await
    .map_err(internal)?;
    Ok(res.rows_affected())
}

async fn machines_using_on<'e, E>(ex: E, id: Uuid) -> LabResult<Vec<String>>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query_scalar(
        "SELECT DISTINCT m.name FROM machines m
         LEFT JOIN machine_guest g ON g.machine_id = m.id
         WHERE g.image_id = $1 OR m.base_image_id = $1
         ORDER BY m.name",
    )
    .bind(id)
    .fetch_all(ex)
    .await
    .map_err(internal)
}

async fn machines_mounting_media_on<'e, E>(ex: E, id: Uuid) -> LabResult<Vec<String>>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query_scalar(
        "SELECT DISTINCT m.name FROM machine_media mm
         JOIN machines m ON m.id = mm.machine_id
         WHERE mm.image_id = $1
         ORDER BY m.name",
    )
    .bind(id)
    .fetch_all(ex)
    .await
    .map_err(internal)
}

/// Names of machines cloned from image `id`.
pub async fn machines_using(db: &Db, id: Uuid) -> LabResult<Vec<String>> {
    machines_using_on(db, id).await
}

async fn images_built_from_on<'e, E>(ex: E, id: Uuid) -> LabResult<Vec<String>>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query_scalar(
        "SELECT x.name FROM images x
         WHERE x.state != 'failed'
           AND (x.built_from = $1
                OR EXISTS (SELECT 1 FROM image_build_inputs b
                           WHERE b.image_id = x.id AND b.source_image_id = $1))
         ORDER BY x.name",
    )
    .bind(id)
    .fetch_all(ex)
    .await
    .map_err(internal)
}

/// Names of non-failed images built from image `id` (via `built_from` or `image_build_inputs`).
pub async fn images_built_from(db: &Db, id: Uuid) -> LabResult<Vec<String>> {
    images_built_from_on(db, id).await
}

// ---------- machine_guest ----------

/// A machine's guest details. `password` is secret: never log or return it to non-owners.
/// It is stored sealed with labd's key (see `crate::secrets`); empty if it can't be opened.
#[derive(Clone, PartialEq)]
pub struct GuestRecord {
    pub machine_id: Uuid,
    pub image_id: Option<Uuid>,
    pub hostname: String,
    pub username: String,
    pub password: String,
    /// Controller-local seed ISO path written by local/test providers (`ImageLibrary::prepare_clone`)
    /// so `ImageLibrary::release` and storage migration can clean up or relocate it. `None` for
    /// remote Protocol v2 workers which stage in-memory `SeedSpec` payloads on the node.
    pub seed_path: Option<String>,
}

impl std::fmt::Debug for GuestRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestRecord")
            .field("machine_id", &self.machine_id)
            .field("image_id", &self.image_id)
            .field("hostname", &self.hostname)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("seed_path", &self.seed_path)
            .finish()
    }
}

#[derive(FromRow)]
struct GuestRow {
    machine_id: Uuid,
    image_id: Option<Uuid>,
    hostname: String,
    username: String,
    password: String,
    password_sealed: bool,
    seed_path: Option<String>,
}

pub async fn insert_guest(db: &Db, sb: &SecretBox, g: &GuestRecord) -> LabResult<()> {
    let sealed = sb.seal(
        &guest_password_purpose(&g.machine_id.to_string()),
        &g.password,
    )?;
    sqlx::query(
        "INSERT INTO machine_guest (machine_id, image_id, hostname, username, password, seed_path,
                                    created_at, password_sealed)
         VALUES ($1, $2, $3, $4, $5, $6, $7, TRUE)
         ON CONFLICT (machine_id) DO UPDATE SET image_id = EXCLUDED.image_id,
            hostname = EXCLUDED.hostname, username = EXCLUDED.username,
            password = EXCLUDED.password, seed_path = EXCLUDED.seed_path,
            password_sealed = TRUE",
    )
    .bind(g.machine_id)
    .bind(g.image_id)
    .bind(&g.hostname)
    .bind(&g.username)
    .bind(sealed)
    .bind(&g.seed_path)
    .bind(now())
    .execute(db)
    .await
    .map_err(internal)?;
    Ok(())
}

pub async fn get_guest(
    db: &Db,
    sb: &SecretBox,
    machine_id: Uuid,
) -> LabResult<Option<GuestRecord>> {
    let row: Option<GuestRow> = sqlx::query_as("SELECT * FROM machine_guest WHERE machine_id = $1")
        .bind(machine_id)
        .fetch_optional(db)
        .await
        .map_err(internal)?;
    Ok(row.map(|r| GuestRecord {
        machine_id: r.machine_id,
        image_id: r.image_id,
        hostname: r.hostname,
        username: r.username,
        password: if r.password_sealed {
            sb.open(
                &guest_password_purpose(&r.machine_id.to_string()),
                &r.password,
            )
            .unwrap_or_else(|e| {
                tracing::warn!(machine = %r.machine_id, "can't decrypt the guest password: {e}");
                String::new()
            })
        } else {
            r.password
        },
        seed_path: r.seed_path,
    }))
}

/// A machine's guest row exactly as stored (the password still sealed with labd's key),
/// for archive manifests: they carry the login the way the database does.
pub async fn get_guest_raw(db: &Db, machine_id: Uuid) -> LabResult<Option<serde_json::Value>> {
    let row: Option<GuestRow> = sqlx::query_as("SELECT * FROM machine_guest WHERE machine_id = $1")
        .bind(machine_id)
        .fetch_optional(db)
        .await
        .map_err(internal)?;
    Ok(row.map(|r| {
        serde_json::json!({
            "image_id": r.image_id,
            "hostname": r.hostname,
            "username": r.username,
            "password": r.password,
            "password_sealed": r.password_sealed,
            "seed_path": r.seed_path,
        })
    }))
}
