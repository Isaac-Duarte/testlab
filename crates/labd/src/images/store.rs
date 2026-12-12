//! PostgreSQL access for the image library (`images`) and per-machine guest details
//! (`machine_guest`). Kept apart from `db.rs`; same conventions (enum names, fixed-width UTC).

use std::str::FromStr;

use lab_core::{
    BakedPackInfo, CustomImageInfo, Image, ImageKind, ImageState, LabError, LabResult, OsFamily,
};
use sqlx::FromRow;
use uuid::Uuid;

use crate::db::{Db, enc, fmt_ts, now, parse_ts};
use crate::error::internal;
use crate::secrets::{SecretBox, guest_password_purpose};

fn dec<T: serde::de::DeserializeOwned>(s: &str) -> LabResult<T> {
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .map_err(|e| LabError::Other(format!("bad enum value {s:?} in database: {e}").into()))
}

fn uuid(s: &str) -> LabResult<Uuid> {
    Uuid::from_str(s).map_err(internal)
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
    id: String,
    catalog_id: String,
    kind: String,
    name: String,
    path: String,
    managed: bool,
    state: String,
    size_bytes: Option<i64>,
    sha256: Option<String>,
    source_url: Option<String>,
    built_from: Option<String>,
    job_id: Option<String>,
    error: Option<String>,
    created_at: String,
    used_by: i64,
    custom: bool,
    description: Option<String>,
    os: Option<String>,
    created_by: Option<String>,
    created_by_login: Option<String>,
    source_machine_id: Option<String>,
    source_machine_name: Option<String>,
    disk_gib: Option<i64>,
    baked_packs_json: String,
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
                i.baked_packs_json::text AS baked_packs_json,
                (SELECT u.login FROM users u WHERE u.id = i.created_by) AS created_by_login,
                (SELECT COUNT(*) FROM machine_guest g WHERE g.image_id = i.id)
              + (SELECT COUNT(*) FROM images x
                 WHERE x.state != 'failed'
                   AND (x.built_from = i.id
                        OR EXISTS (SELECT 1 FROM image_build_inputs b
                                   WHERE b.image_id = x.id AND b.source_image_id = i.id))) AS used_by,
                (SELECT string_agg(m.name, chr(10)) FROM machine_guest g
                   JOIN machines m ON m.id = g.machine_id WHERE g.image_id = i.id) AS used_by_machines,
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
    fn custom_info(&self) -> LabResult<Option<CustomImageInfo>> {
        if !self.custom {
            return Ok(None);
        }
        Ok(Some(CustomImageInfo {
            description: self.description.clone().unwrap_or_default(),
            os: self
                .os
                .as_deref()
                .map(dec)
                .transpose()?
                .unwrap_or(OsFamily::Windows),
            created_by: self
                .created_by
                .as_deref()
                .map(uuid)
                .transpose()?
                .unwrap_or_default(),
            created_by_login: self.created_by_login.clone().unwrap_or_default(),
            source_machine_id: self
                .source_machine_id
                .as_deref()
                .map(uuid)
                .transpose()?
                .unwrap_or_default(),
            source_machine_name: self.source_machine_name.clone().unwrap_or_default(),
            disk_gib: self.disk_gib.unwrap_or(0).max(0) as u64,
        }))
    }

    fn into_record(self) -> LabResult<ImageRecord> {
        let custom = self.custom_info()?;
        let baked_packs: Vec<BakedPackInfo> =
            serde_json::from_str(&self.baked_packs_json).unwrap_or_default();
        Ok(ImageRecord {
            image: Image {
                id: uuid(&self.id)?,
                catalog_id: self.catalog_id,
                kind: dec(&self.kind)?,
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
                job_id: self.job_id.as_deref().map(uuid).transpose()?,
                error: self.error,
                created_at: parse_ts(&self.created_at)?,
                custom,
                baked_packs,
            },
            source_url: self.source_url,
            built_from: self.built_from.as_deref().map(uuid).transpose()?,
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
    let baked_packs_json = serde_json::to_string(&i.baked_packs).map_err(internal)?;
    let mut tx = db.begin().await.map_err(internal)?;
    sqlx::query(
        "INSERT INTO images (id, catalog_id, kind, name, path, managed, state, size_bytes, sha256,
                             source_url, built_from, job_id, error, created_at,
                             custom, description, os, created_by, source_machine_id,
                             source_machine_name, disk_gib, baked_packs_json)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                 $15, $16, $17, $18, $19, $20, $21, $22::jsonb)",
    )
    .bind(i.id.to_string())
    .bind(&i.catalog_id)
    .bind(enc(&i.kind)?)
    .bind(&i.name)
    .bind(&i.path)
    .bind(i.managed)
    .bind(enc(&i.state)?)
    .bind(i.size_bytes.map(|s| s as i64))
    .bind(&i.sha256)
    .bind(&r.source_url)
    .bind(r.built_from.map(|b| b.to_string()))
    .bind(i.job_id.map(|j| j.to_string()))
    .bind(&i.error)
    .bind(fmt_ts(i.created_at))
    .bind(c.is_some())
    .bind(c.map(|c| c.description.clone()))
    .bind(c.map(|c| enc(&c.os)).transpose()?)
    .bind(c.map(|c| c.created_by.to_string()))
    .bind(c.map(|c| c.source_machine_id.to_string()))
    .bind(c.map(|c| c.source_machine_name.clone()))
    .bind(c.map(|c| c.disk_gib as i64))
    .bind(baked_packs_json)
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
    let image_id_str = i.id.to_string();
    for src in inputs {
        sqlx::query(
            "INSERT INTO image_build_inputs (image_id, source_image_id)
             VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(&image_id_str)
        .bind(src.to_string())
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
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT source_image_id FROM image_build_inputs WHERE image_id = $1
         UNION
         SELECT built_from FROM images WHERE id = $1 AND built_from IS NOT NULL
         ORDER BY 1",
    )
    .bind(image_id.to_string())
    .fetch_all(db)
    .await
    .map_err(internal)?;
    rows.into_iter().map(|s| uuid(&s)).collect()
}

/// Persist the `baked_packs_json` captured during `MakeImage`.
pub async fn set_image_baked_packs(
    db: &Db,
    id: Uuid,
    baked_packs: &[BakedPackInfo],
) -> LabResult<()> {
    let encoded = serde_json::to_string(baked_packs).map_err(internal)?;
    sqlx::query("UPDATE images SET baked_packs_json = $2::jsonb WHERE id = $1")
        .bind(id.to_string())
        .bind(encoded)
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
}

/// Rename a custom image and/or change its description.
pub async fn update_custom_image(
    db: &Db,
    id: Uuid,
    name: Option<&str>,
    description: Option<&str>,
) -> LabResult<()> {
    sqlx::query(
        "UPDATE images SET name = COALESCE($2, name), description = COALESCE($3, description)
         WHERE id = $1 AND custom = TRUE",
    )
    .bind(id.to_string())
    .bind(name)
    .bind(description)
    .execute(db)
    .await
    .map_err(internal)?;
    Ok(())
}

/// A custom image (any state) with this name, case-insensitively, other than `except`.
pub async fn custom_name_taken(db: &Db, name: &str, except: Option<Uuid>) -> LabResult<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM images WHERE custom = TRUE AND LOWER(name) = LOWER($1) AND id != $2",
    )
    .bind(name)
    .bind(except.map(|e| e.to_string()).unwrap_or_default())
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
        .bind(id.to_string())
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
    .bind(id.to_string())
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
        .bind(id.to_string())
        .bind(path)
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
}

pub async fn set_image_job(db: &Db, id: Uuid, job: Uuid) -> LabResult<()> {
    sqlx::query("UPDATE images SET job_id = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(job.to_string())
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
}

pub async fn delete_image(db: &Db, id: Uuid) -> LabResult<()> {
    sqlx::query("DELETE FROM images WHERE id = $1")
        .bind(id.to_string())
        .execute(db)
        .await
        .map_err(internal)?;
    Ok(())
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

/// Names of machines cloned from image `id`.
pub async fn machines_using(db: &Db, id: Uuid) -> LabResult<Vec<String>> {
    sqlx::query_scalar(
        "SELECT m.name FROM machine_guest g JOIN machines m ON m.id = g.machine_id
         WHERE g.image_id = $1 ORDER BY m.name",
    )
    .bind(id.to_string())
    .fetch_all(db)
    .await
    .map_err(internal)
}

/// Names of non-failed images built from image `id` (via `built_from` or `image_build_inputs`).
pub async fn images_built_from(db: &Db, id: Uuid) -> LabResult<Vec<String>> {
    sqlx::query_scalar(
        "SELECT x.name FROM images x
         WHERE x.state != 'failed'
           AND (x.built_from = $1
                OR EXISTS (SELECT 1 FROM image_build_inputs b
                           WHERE b.image_id = x.id AND b.source_image_id = $1))
         ORDER BY x.name",
    )
    .bind(id.to_string())
    .fetch_all(db)
    .await
    .map_err(internal)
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
    machine_id: String,
    image_id: Option<String>,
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
    .bind(g.machine_id.to_string())
    .bind(g.image_id.map(|i| i.to_string()))
    .bind(&g.hostname)
    .bind(&g.username)
    .bind(sealed)
    .bind(&g.seed_path)
    .bind(fmt_ts(now()))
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
        .bind(machine_id.to_string())
        .fetch_optional(db)
        .await
        .map_err(internal)?;
    row.map(|r| {
        Ok(GuestRecord {
            machine_id: uuid(&r.machine_id)?,
            image_id: r.image_id.as_deref().map(uuid).transpose()?,
            hostname: r.hostname,
            username: r.username,
            password: if r.password_sealed {
                sb.open(&guest_password_purpose(&r.machine_id), &r.password)
                    .unwrap_or_else(|e| {
                        tracing::warn!(machine = %r.machine_id, "can't decrypt the guest password: {e}");
                        String::new()
                    })
            } else {
                r.password
            },
            seed_path: r.seed_path,
        })
    })
    .transpose()
}

/// A machine's guest row exactly as stored (the password still sealed with labd's key),
/// for archive manifests: they carry the login the way the database does.
pub async fn get_guest_raw(db: &Db, machine_id: Uuid) -> LabResult<Option<serde_json::Value>> {
    let row: Option<GuestRow> = sqlx::query_as("SELECT * FROM machine_guest WHERE machine_id = $1")
        .bind(machine_id.to_string())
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
