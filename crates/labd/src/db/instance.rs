//! Stable daemon instance identifier persistence.

use lab_core::LabResult;
use uuid::Uuid;

use super::{Db, DbExt, now};

/// This `labd`'s stable instance id: a random UUID created on first start and preserved
/// across restarts so every VM defined by this daemon can be stamped with its owner instance.
pub async fn instance_id(db: &Db) -> LabResult<String> {
    sqlx::query(
        "INSERT INTO labd_instance (id, instance_id, created_at) VALUES (1, $1, $2)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(now())
    .execute(db)
    .await
    .db()?;
    let id: Uuid = sqlx::query_scalar("SELECT instance_id FROM labd_instance WHERE id = 1")
        .fetch_one(db)
        .await
        .db()?;
    Ok(id.to_string())
}
