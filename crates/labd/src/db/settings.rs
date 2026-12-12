//! JSON key-value settings persistence (`settings` table).

use lab_core::{LabResult, Quota};
use serde::{Serialize, de::DeserializeOwned};
use time::OffsetDateTime;

use super::{Db, DbExt, now};
use crate::error::internal;

pub async fn get_setting<T: DeserializeOwned>(db: &Db, key: &str) -> LabResult<Option<T>> {
    let v: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT value_json FROM settings WHERE key = $1")
            .bind(key)
            .fetch_optional(db)
            .await
            .db()?;
    v.map(|val| serde_json::from_value(val).map_err(internal))
        .transpose()
}

pub async fn set_setting<T: Serialize>(db: &Db, key: &str, value: &T) -> LabResult<()> {
    let json = serde_json::to_value(value).map_err(internal)?;
    sqlx::query(
        "INSERT INTO settings (key, value_json, updated_at) VALUES ($1, $2, $3)
         ON CONFLICT (key) DO UPDATE SET value_json = EXCLUDED.value_json, updated_at = EXCLUDED.updated_at",
    )
    .bind(key)
    .bind(json)
    .bind(now())
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// A setting with who/when metadata: `(value, updated_at, updated_by)`.
pub async fn get_setting_meta<T: DeserializeOwned>(
    db: &Db,
    key: &str,
) -> LabResult<Option<(T, OffsetDateTime, Option<String>)>> {
    let row: Option<(serde_json::Value, OffsetDateTime, Option<String>)> =
        sqlx::query_as("SELECT value_json, updated_at, updated_by FROM settings WHERE key = $1")
            .bind(key)
            .fetch_optional(db)
            .await
            .db()?;
    row.map(|(v, at, by)| Ok((serde_json::from_value(v).map_err(internal)?, at, by)))
        .transpose()
}

/// Save a setting and record who changed it.
pub async fn set_setting_by<T: Serialize>(
    db: &Db,
    key: &str,
    value: &T,
    by: &str,
) -> LabResult<()> {
    let json = serde_json::to_value(value).map_err(internal)?;
    sqlx::query(
        "INSERT INTO settings (key, value_json, updated_at, updated_by) VALUES ($1, $2, $3, $4)
         ON CONFLICT (key) DO UPDATE SET value_json = EXCLUDED.value_json,
             updated_at = EXCLUDED.updated_at, updated_by = EXCLUDED.updated_by",
    )
    .bind(key)
    .bind(json)
    .bind(now())
    .bind(by)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

pub async fn default_quota(db: &Db) -> LabResult<Quota> {
    Ok(get_setting(db, "default_quota").await?.unwrap_or(Quota {
        max_vcpus: 16,
        max_memory_mib: 32768,
        max_disk_gib: 400,
        max_running: 3,
    }))
}
