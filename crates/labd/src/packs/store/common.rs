//! Shared PostgreSQL helpers for pack/profile/runbook audience access join tables,
//! sealed-secret tables, and `GitOps` pruning.

use std::collections::{BTreeMap, HashMap, HashSet};

use lab_core::{LabError, LabResult, ResourceVisibility};
use time::OffsetDateTime;
use uuid::Uuid;

use super::ResourceAccessSpec;
use crate::db::{Db, DbExt, is_foreign_key_violation};
use crate::error::internal;
use crate::secrets::SecretBox;

/// Static table/column descriptor for a resource's group and user audience join tables.
#[derive(Clone, Copy)]
pub(super) struct AccessTables {
    pub groups: &'static str,
    pub users: &'static str,
    pub id_col: &'static str,
}

impl AccessTables {
    pub(super) async fn load_ids(self, db: &Db, id: Uuid) -> LabResult<(Vec<Uuid>, Vec<Uuid>)> {
        let groups: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT group_id FROM {} WHERE {} = $1 ORDER BY group_id",
            self.groups, self.id_col
        )))
        .bind(id)
        .fetch_all(db)
        .await
        .db()?;
        let users: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT user_id FROM {} WHERE {} = $1 ORDER BY user_id",
            self.users, self.id_col
        )))
        .bind(id)
        .fetch_all(db)
        .await
        .db()?;
        Ok((groups, users))
    }

    pub(super) async fn load_all_maps(
        self,
        db: &Db,
    ) -> LabResult<(HashMap<Uuid, Vec<Uuid>>, HashMap<Uuid, Vec<Uuid>>)> {
        let group_rows: Vec<(Uuid, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {col}, group_id FROM {tbl} ORDER BY {col}, group_id",
            col = self.id_col,
            tbl = self.groups,
        )))
        .fetch_all(db)
        .await
        .db()?;
        let user_rows: Vec<(Uuid, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {col}, user_id FROM {tbl} ORDER BY {col}, user_id",
            col = self.id_col,
            tbl = self.users,
        )))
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

    pub(super) async fn replace_rows(
        self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        id: Uuid,
        access: &ResourceAccessSpec,
    ) -> LabResult<()> {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {} WHERE {} = $1",
            self.groups, self.id_col
        )))
        .bind(id)
        .execute(&mut **tx)
        .await
        .db()?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {} WHERE {} = $1",
            self.users, self.id_col
        )))
        .bind(id)
        .execute(&mut **tx)
        .await
        .db()?;

        if access.visibility != ResourceVisibility::Scoped {
            return Ok(());
        }

        let insert_group = format!(
            "INSERT INTO {} ({}, group_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            self.groups, self.id_col
        );
        for &gid in &access.allowed_group_ids {
            match sqlx::query(sqlx::AssertSqlSafe(insert_group.as_str()))
                .bind(id)
                .bind(gid)
                .execute(&mut **tx)
                .await
            {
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

        let insert_user = format!(
            "INSERT INTO {} ({}, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            self.users, self.id_col
        );
        for &uid in &access.shared_user_ids {
            match sqlx::query(sqlx::AssertSqlSafe(insert_user.as_str()))
                .bind(id)
                .bind(uid)
                .execute(&mut **tx)
                .await
            {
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
}

/// Static table/column + AAD descriptor for a sealed-secret child table.
#[derive(Clone, Copy)]
pub(super) struct SecretTable {
    pub table: &'static str,
    pub id_col: &'static str,
    pub aad: fn(Uuid, &str) -> String,
}

impl SecretTable {
    pub(super) async fn list_keys(self, db: &Db, id: Uuid) -> LabResult<Vec<String>> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT param_key FROM {} WHERE {} = $1 ORDER BY param_key",
            self.table, self.id_col
        )))
        .bind(id)
        .fetch_all(db)
        .await
        .db()
    }

    pub(super) async fn insert_all(
        self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        sb: &SecretBox,
        id: Uuid,
        secrets: &BTreeMap<String, String>,
        ts: OffsetDateTime,
    ) -> LabResult<()> {
        let sql = format!(
            "INSERT INTO {} ({}, param_key, ciphertext, updated_at) VALUES ($1, $2, $3, $4)",
            self.table, self.id_col
        );
        for (key, plain) in secrets {
            if plain.is_empty() {
                continue;
            }
            let ct = sb.seal(&(self.aad)(id, key), plain)?;
            sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(id)
                .bind(key)
                .bind(ct)
                .bind(ts)
                .execute(&mut **tx)
                .await
                .db()?;
        }
        Ok(())
    }

    pub(super) async fn sync(
        self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        sb: &SecretBox,
        id: Uuid,
        secrets: Option<&BTreeMap<String, String>>,
        clear_secrets: &[String],
        ts: OffsetDateTime,
    ) -> LabResult<()> {
        let delete_sql = format!(
            "DELETE FROM {} WHERE {} = $1 AND param_key = $2",
            self.table, self.id_col
        );
        for key in clear_secrets {
            sqlx::query(sqlx::AssertSqlSafe(delete_sql.as_str()))
                .bind(id)
                .bind(key)
                .execute(&mut **tx)
                .await
                .db()?;
        }
        if let Some(map) = secrets {
            let upsert_sql = format!(
                "INSERT INTO {tbl} ({col}, param_key, ciphertext, updated_at)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT ({col}, param_key)
                 DO UPDATE SET ciphertext = EXCLUDED.ciphertext, updated_at = EXCLUDED.updated_at",
                tbl = self.table,
                col = self.id_col,
            );
            for (key, plain) in map {
                if plain.is_empty() {
                    sqlx::query(sqlx::AssertSqlSafe(delete_sql.as_str()))
                        .bind(id)
                        .bind(key)
                        .execute(&mut **tx)
                        .await
                        .db()?;
                } else {
                    let ct = sb.seal(&(self.aad)(id, key), plain)?;
                    sqlx::query(sqlx::AssertSqlSafe(upsert_sql.as_str()))
                        .bind(id)
                        .bind(key)
                        .bind(ct)
                        .bind(ts)
                        .execute(&mut **tx)
                        .await
                        .db()?;
                }
            }
        }
        Ok(())
    }

    pub(super) async fn open_all(
        self,
        db: &Db,
        sb: &SecretBox,
        id: Uuid,
    ) -> LabResult<BTreeMap<String, String>> {
        let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT param_key, ciphertext FROM {} WHERE {} = $1",
            self.table, self.id_col
        )))
        .bind(id)
        .fetch_all(db)
        .await
        .db()?;
        let mut out = BTreeMap::new();
        for (key, ct) in rows {
            let plain = sb.open(&(self.aad)(id, &key), &ct)?;
            out.insert(key, plain);
        }
        Ok(out)
    }

    pub(super) async fn list_all_sealed(self, db: &Db) -> LabResult<Vec<(Uuid, String, String)>> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {}, param_key, ciphertext FROM {}",
            self.id_col, self.table
        )))
        .fetch_all(db)
        .await
        .db()
    }
}

/// Prune global `gitops` rows from `table` whose lowercased slug is not in `keep_slugs_lower`.
/// When `fk_keep_warn` is `Some`, rows still referenced by foreign keys are kept with a warning.
pub(super) async fn prune_missing_gitops<S: std::hash::BuildHasher>(
    db: &Db,
    table: &'static str,
    keep_slugs_lower: &HashSet<String, S>,
    fk_keep_warn: Option<&'static str>,
) -> LabResult<Vec<String>> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id, slug FROM {table} WHERE scope = 'global' AND source = 'gitops'"
    )))
    .fetch_all(db)
    .await
    .db()?;
    let delete_sql = format!("DELETE FROM {table} WHERE id = $1");
    let mut removed = Vec::new();
    for (id, slug) in rows {
        if keep_slugs_lower.contains(&slug.to_ascii_lowercase()) {
            continue;
        }
        match sqlx::query(sqlx::AssertSqlSafe(delete_sql.as_str()))
            .bind(id)
            .execute(db)
            .await
        {
            Ok(_) => removed.push(slug),
            Err(e) if fk_keep_warn.is_some() && is_foreign_key_violation(&e) => {
                if let Some(msg) = fk_keep_warn {
                    tracing::warn!(slug = %slug, "{msg}");
                }
            }
            Err(e) => return Err(internal(e)),
        }
    }
    Ok(removed)
}
