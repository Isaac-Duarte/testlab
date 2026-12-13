//! Persistence for worker node updates (`node_updates`), fleet rollouts (`node_rollouts`),
//! controller-hosted signed releases (`node_releases`), and global update policy (`settings`
//! key `'node_update_policy'`).

use lab_core::{
    ApiError, LabError, LabResult, NodeReleaseAsset, NodeRolloutState, NodeRolloutStatus,
    NodeUpdateDrainMode, NodeUpdatePolicy, NodeUpdateRecord, NodeUpdateState, NodeUpdateTrigger,
};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Db, DbExt, get_setting, is_unique_violation, now, set_setting, set_setting_by};
use crate::error::internal;

/// `settings` table key storing the global [`NodeUpdatePolicy`] JSON document.
pub const NODE_UPDATE_POLICY_KEY: &str = "node_update_policy";

/// Load the global fleet node update policy (defaults to safe `manual` mode when unset).
pub async fn get_node_update_policy(db: &Db) -> LabResult<NodeUpdatePolicy> {
    Ok(get_setting(db, NODE_UPDATE_POLICY_KEY)
        .await?
        .unwrap_or_default())
}

/// Persist the global fleet node update policy, optionally recording the admin actor.
pub async fn set_node_update_policy(
    db: &Db,
    policy: &NodeUpdatePolicy,
    by: Option<&str>,
) -> LabResult<()> {
    match by {
        Some(actor) => set_setting_by(db, NODE_UPDATE_POLICY_KEY, policy, actor).await,
        None => set_setting(db, NODE_UPDATE_POLICY_KEY, policy).await,
    }
}

// ---------- node_updates ----------

/// Full persisted row for a single worker node update operation (`node_updates` table).
#[derive(Debug, Clone, PartialEq)]
pub struct NodeUpdateDbRecord {
    pub id: Uuid,
    pub node_id: String,
    pub rollout_id: Option<Uuid>,
    pub job_id: Option<Uuid>,
    pub trigger: NodeUpdateTrigger,
    pub state: NodeUpdateState,
    pub from_version: Option<String>,
    pub to_version: String,
    pub drain_mode: NodeUpdateDrainMode,
    pub pre_update_draining: bool,
    pub pre_boot_id: Option<String>,
    pub staged_sha256: Option<String>,
    pub hibernated_machine_ids: Vec<Uuid>,
    pub error: Option<ApiError>,
    pub started_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub finished_at: Option<OffsetDateTime>,
}

impl NodeUpdateDbRecord {
    /// Project into the public API [`NodeUpdateRecord`] DTO.
    #[must_use]
    pub fn to_api(&self) -> NodeUpdateRecord {
        NodeUpdateRecord {
            id: self.id,
            node_id: self.node_id.clone(),
            rollout_id: self.rollout_id,
            job_id: self.job_id,
            trigger: self.trigger,
            state: self.state,
            from_version: self.from_version.clone(),
            to_version: self.to_version.clone(),
            drain_mode: self.drain_mode,
            error: self.error.clone(),
            started_at: self.started_at,
            updated_at: self.updated_at,
            finished_at: self.finished_at,
        }
    }
}

#[derive(FromRow)]
struct NodeUpdateRow {
    id: Uuid,
    node_id: String,
    rollout_id: Option<Uuid>,
    job_id: Option<Uuid>,
    trigger: String,
    state: String,
    from_version: Option<String>,
    to_version: String,
    drain_mode: String,
    pre_update_draining: bool,
    pre_boot_id: Option<String>,
    staged_sha256: Option<String>,
    hibernated_machine_ids_json: Json<Vec<Uuid>>,
    error_json: Option<Json<ApiError>>,
    started_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    finished_at: Option<OffsetDateTime>,
}

impl TryFrom<NodeUpdateRow> for NodeUpdateDbRecord {
    type Error = LabError;

    fn try_from(r: NodeUpdateRow) -> LabResult<Self> {
        Ok(Self {
            id: r.id,
            node_id: r.node_id,
            rollout_id: r.rollout_id,
            job_id: r.job_id,
            trigger: r
                .trigger
                .parse()
                .map_err(|e: String| LabError::Other(e.into()))?,
            state: r
                .state
                .parse()
                .map_err(|e: String| LabError::Other(e.into()))?,
            from_version: r.from_version,
            to_version: r.to_version,
            drain_mode: r
                .drain_mode
                .parse()
                .map_err(|e: String| LabError::Other(e.into()))?,
            pre_update_draining: r.pre_update_draining,
            pre_boot_id: r.pre_boot_id,
            staged_sha256: r.staged_sha256,
            hibernated_machine_ids: r.hibernated_machine_ids_json.0,
            error: r.error_json.map(|e| e.0),
            started_at: r.started_at,
            updated_at: r.updated_at,
            finished_at: r.finished_at,
        })
    }
}

/// Insert a new `node_updates` row (fails with `409 Conflict` if an active update already exists
/// for `rec.node_id`).
pub async fn insert_node_update(db: &Db, rec: &NodeUpdateDbRecord) -> LabResult<()> {
    let res = sqlx::query(
        "INSERT INTO node_updates
            (id, node_id, rollout_id, job_id, trigger, state, from_version, to_version,
             drain_mode, pre_update_draining, pre_boot_id, staged_sha256,
             hibernated_machine_ids_json, error_json, started_at, updated_at, finished_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
    )
    .bind(rec.id)
    .bind(&rec.node_id)
    .bind(rec.rollout_id)
    .bind(rec.job_id)
    .bind(rec.trigger.as_str())
    .bind(rec.state.as_str())
    .bind(&rec.from_version)
    .bind(&rec.to_version)
    .bind(rec.drain_mode.as_str())
    .bind(rec.pre_update_draining)
    .bind(&rec.pre_boot_id)
    .bind(&rec.staged_sha256)
    .bind(Json(&rec.hibernated_machine_ids))
    .bind(rec.error.as_ref().map(Json))
    .bind(rec.started_at)
    .bind(rec.updated_at)
    .bind(rec.finished_at)
    .execute(db)
    .await;
    match res {
        Ok(_) => Ok(()),
        Err(e) if is_unique_violation(&e) => Err(LabError::conflict(
            format!("An update is already in progress on node '{}'", rec.node_id),
            Some("Wait for the current update to complete or cancel it before starting another."),
        )),
        Err(e) => Err(internal(e)),
    }
}

/// Fetch one `node_updates` row by primary key.
pub async fn get_node_update(db: &Db, id: Uuid) -> LabResult<Option<NodeUpdateDbRecord>> {
    sqlx::query_as::<_, NodeUpdateRow>("SELECT * FROM node_updates WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
        .db()?
        .map(NodeUpdateDbRecord::try_from)
        .transpose()
}

/// Fetch the currently active `node_updates` row for `node_id`, if any.
pub async fn get_active_node_update(
    db: &Db,
    node_id: &str,
) -> LabResult<Option<NodeUpdateDbRecord>> {
    sqlx::query_as::<_, NodeUpdateRow>(
        "SELECT * FROM node_updates
         WHERE node_id = $1
           AND state IN ('queued', 'staging', 'draining', 'quiescing', 'applying', 'restarting', 'verifying')
         LIMIT 1",
    )
    .bind(node_id)
    .fetch_optional(db)
    .await
    .db()?
    .map(NodeUpdateDbRecord::try_from)
    .transpose()
}

/// List all currently active `node_updates` rows across the fleet (for startup recovery and
/// live `NodeInfo` hydration).
pub async fn list_active_node_updates(db: &Db) -> LabResult<Vec<NodeUpdateDbRecord>> {
    sqlx::query_as::<_, NodeUpdateRow>(
        "SELECT * FROM node_updates
         WHERE state IN ('queued', 'staging', 'draining', 'quiescing', 'applying', 'restarting', 'verifying')
         ORDER BY started_at ASC",
    )
    .fetch_all(db)
    .await
    .db()?
    .into_iter()
    .map(NodeUpdateDbRecord::try_from)
    .collect()
}

/// List recent `node_updates` across all nodes, newest first.
pub async fn list_recent_node_updates(db: &Db, limit: u32) -> LabResult<Vec<NodeUpdateDbRecord>> {
    sqlx::query_as::<_, NodeUpdateRow>(
        "SELECT * FROM node_updates ORDER BY started_at DESC, id DESC LIMIT $1",
    )
    .bind(i64::from(limit.clamp(1, 200)))
    .fetch_all(db)
    .await
    .db()?
    .into_iter()
    .map(NodeUpdateDbRecord::try_from)
    .collect()
}

/// List `node_updates` belonging to a specific `rollout_id`.
pub async fn list_rollout_node_updates(
    db: &Db,
    rollout_id: Uuid,
) -> LabResult<Vec<NodeUpdateDbRecord>> {
    sqlx::query_as::<_, NodeUpdateRow>(
        "SELECT * FROM node_updates WHERE rollout_id = $1 ORDER BY started_at ASC",
    )
    .bind(rollout_id)
    .fetch_all(db)
    .await
    .db()?
    .into_iter()
    .map(NodeUpdateDbRecord::try_from)
    .collect()
}

/// Check whether `node_id` has a terminal `failed`/`rolled_back` automated update targeting `to_version`
/// more recently than any succeeded update for `to_version` (prevents auto-policy crash loops).
pub async fn has_recent_failed_update_for_version(
    db: &Db,
    node_id: &str,
    to_version: &str,
) -> LabResult<bool> {
    let last_state: Option<String> = sqlx::query_scalar(
        "SELECT state FROM node_updates
         WHERE node_id = $1 AND to_version = $2
           AND state IN ('succeeded', 'failed', 'rolled_back')
         ORDER BY started_at DESC
         LIMIT 1",
    )
    .bind(node_id)
    .bind(to_version)
    .fetch_optional(db)
    .await
    .db()?;
    Ok(matches!(
        last_state.as_deref(),
        Some("failed" | "rolled_back")
    ))
}

/// Update mutable execution fields on an existing `node_updates` row.
#[expect(
    clippy::too_many_arguments,
    reason = "direct column update for node update state transitions"
)]
pub async fn update_node_update(
    db: &Db,
    id: Uuid,
    state: NodeUpdateState,
    job_id: Option<Uuid>,
    pre_boot_id: Option<&str>,
    staged_sha256: Option<&str>,
    hibernated_machine_ids: Option<&[Uuid]>,
    error: Option<&ApiError>,
    finished_at: Option<OffsetDateTime>,
) -> LabResult<()> {
    sqlx::query(
        "UPDATE node_updates
         SET state = $2,
             job_id = COALESCE($3, job_id),
             pre_boot_id = COALESCE($4, pre_boot_id),
             staged_sha256 = COALESCE($5, staged_sha256),
             hibernated_machine_ids_json = COALESCE($6, hibernated_machine_ids_json),
             error_json = CASE WHEN $7 THEN $8 ELSE error_json END,
             updated_at = $9,
             finished_at = COALESCE($10, finished_at)
         WHERE id = $1",
    )
    .bind(id)
    .bind(state.as_str())
    .bind(job_id)
    .bind(pre_boot_id)
    .bind(staged_sha256)
    .bind(hibernated_machine_ids.map(Json))
    .bind(error.is_some() || state == NodeUpdateState::Succeeded)
    .bind(error.map(Json))
    .bind(now())
    .bind(finished_at)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Update `pre_update_draining` recorded on a `node_updates` row right before cordoning the node.
pub async fn set_node_update_pre_draining(
    db: &Db,
    id: Uuid,
    pre_update_draining: bool,
) -> LabResult<()> {
    sqlx::query("UPDATE node_updates SET pre_update_draining = $2, updated_at = $3 WHERE id = $1")
        .bind(id)
        .bind(pre_update_draining)
        .bind(now())
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Aggregate terminal update counts `(node_id, outcome, count)` for Prometheus
/// `testlab_node_updates_total{node,outcome}`.
pub async fn count_node_updates_by_outcome(db: &Db) -> LabResult<Vec<(String, String, u64)>> {
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT node_id, state, COUNT(*)
         FROM node_updates
         WHERE state IN ('succeeded', 'failed', 'rolled_back', 'cancelled')
         GROUP BY node_id, state
         ORDER BY node_id, state",
    )
    .fetch_all(db)
    .await
    .db()?;
    Ok(rows
        .into_iter()
        .map(|(node_id, state, count)| (node_id, state, count.max(0) as u64))
        .collect())
}

// ---------- node_rollouts ----------

#[derive(FromRow)]
struct NodeRolloutRow {
    id: Uuid,
    state: String,
    trigger: String,
    target_version: String,
    drain_mode: String,
    max_concurrent: i32,
    pause_on_failure: bool,
    node_ids_json: Json<Vec<String>>,
    completed_node_ids_json: Json<Vec<String>>,
    skipped_node_ids_json: Json<Vec<String>>,
    failed_node_id: Option<String>,
    pause_reason: Option<String>,
    last_error_json: Option<Json<ApiError>>,
    created_by: Option<Uuid>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    finished_at: Option<OffsetDateTime>,
}

impl TryFrom<NodeRolloutRow> for NodeRolloutStatus {
    type Error = LabError;

    fn try_from(r: NodeRolloutRow) -> LabResult<Self> {
        Ok(Self {
            id: r.id,
            state: r
                .state
                .parse()
                .map_err(|e: String| LabError::Other(e.into()))?,
            trigger: r
                .trigger
                .parse()
                .map_err(|e: String| LabError::Other(e.into()))?,
            target_version: r.target_version,
            drain_mode: r
                .drain_mode
                .parse()
                .map_err(|e: String| LabError::Other(e.into()))?,
            max_concurrent: r.max_concurrent.max(1) as u32,
            pause_on_failure: r.pause_on_failure,
            node_ids: r.node_ids_json.0,
            completed_node_ids: r.completed_node_ids_json.0,
            skipped_node_ids: r.skipped_node_ids_json.0,
            failed_node_id: r.failed_node_id,
            pause_reason: r.pause_reason,
            last_error: r.last_error_json.map(|e| e.0),
            created_by: r.created_by,
            created_at: r.created_at,
            updated_at: r.updated_at,
            finished_at: r.finished_at,
        })
    }
}

/// Insert a new fleet rollout (fails with `409 Conflict` if another rollout is `running` or `paused`).
pub async fn insert_node_rollout(db: &Db, rollout: &NodeRolloutStatus) -> LabResult<()> {
    let res = sqlx::query(
        "INSERT INTO node_rollouts
            (id, state, trigger, target_version, drain_mode, max_concurrent, pause_on_failure,
             node_ids_json, completed_node_ids_json, skipped_node_ids_json, failed_node_id,
             pause_reason, last_error_json, created_by, created_at, updated_at, finished_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
    )
    .bind(rollout.id)
    .bind(rollout.state.as_str())
    .bind(rollout.trigger.as_str())
    .bind(&rollout.target_version)
    .bind(rollout.drain_mode.as_str())
    .bind(rollout.max_concurrent.clamp(1, 10) as i32)
    .bind(rollout.pause_on_failure)
    .bind(Json(&rollout.node_ids))
    .bind(Json(&rollout.completed_node_ids))
    .bind(Json(&rollout.skipped_node_ids))
    .bind(&rollout.failed_node_id)
    .bind(&rollout.pause_reason)
    .bind(rollout.last_error.as_ref().map(Json))
    .bind(rollout.created_by)
    .bind(rollout.created_at)
    .bind(rollout.updated_at)
    .bind(rollout.finished_at)
    .execute(db)
    .await;
    match res {
        Ok(_) => Ok(()),
        Err(e) if is_unique_violation(&e) => Err(LabError::conflict(
            "Another fleet node update rollout is already active",
            Some("Pause, resume, or cancel the existing rollout first."),
        )),
        Err(e) => Err(internal(e)),
    }
}

/// Fetch one rollout by id.
pub async fn get_node_rollout(db: &Db, id: Uuid) -> LabResult<Option<NodeRolloutStatus>> {
    sqlx::query_as::<_, NodeRolloutRow>("SELECT * FROM node_rollouts WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
        .db()?
        .map(NodeRolloutStatus::try_from)
        .transpose()
}

/// Fetch the single active (`running` or `paused`) fleet rollout, if any.
pub async fn get_active_node_rollout(db: &Db) -> LabResult<Option<NodeRolloutStatus>> {
    sqlx::query_as::<_, NodeRolloutRow>(
        "SELECT * FROM node_rollouts WHERE state IN ('running', 'paused') LIMIT 1",
    )
    .fetch_optional(db)
    .await
    .db()?
    .map(NodeRolloutStatus::try_from)
    .transpose()
}

/// Persist all mutable progress/state fields of a [`NodeRolloutStatus`].
pub async fn update_node_rollout(db: &Db, rollout: &NodeRolloutStatus) -> LabResult<()> {
    sqlx::query(
        "UPDATE node_rollouts
         SET state = $2,
             completed_node_ids_json = $3,
             skipped_node_ids_json = $4,
             failed_node_id = $5,
             pause_reason = $6,
             last_error_json = $7,
             updated_at = $8,
             finished_at = $9
         WHERE id = $1",
    )
    .bind(rollout.id)
    .bind(rollout.state.as_str())
    .bind(Json(&rollout.completed_node_ids))
    .bind(Json(&rollout.skipped_node_ids))
    .bind(&rollout.failed_node_id)
    .bind(&rollout.pause_reason)
    .bind(rollout.last_error.as_ref().map(Json))
    .bind(rollout.updated_at)
    .bind(rollout.finished_at)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Convenience check for Prometheus `testlab_node_rollout_paused` and `/api/system/health`.
pub async fn is_active_rollout_paused(db: &Db) -> LabResult<bool> {
    let active = get_active_node_rollout(db).await?;
    Ok(active.is_some_and(|r| r.state == NodeRolloutState::Paused))
}

// ---------- node_releases ----------

/// Persisted metadata row for a controller-hosted signed `lab-node` release binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeReleaseDbRecord {
    pub version: String,
    pub target_triple: String,
    pub filename: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub object_key: String,
    pub uploaded_by: Option<Uuid>,
    pub uploaded_at: OffsetDateTime,
}

impl NodeReleaseDbRecord {
    /// Project into the public API [`NodeReleaseAsset`] DTO.
    #[must_use]
    pub fn to_api(&self) -> NodeReleaseAsset {
        NodeReleaseAsset {
            version: self.version.clone(),
            target_triple: self.target_triple.clone(),
            filename: self.filename.clone(),
            sha256: self.sha256.clone(),
            size_bytes: self.size_bytes,
            uploaded_at: self.uploaded_at,
        }
    }
}

#[derive(FromRow)]
struct NodeReleaseRow {
    version: String,
    target_triple: String,
    filename: String,
    sha256: String,
    size_bytes: i64,
    object_key: String,
    uploaded_by: Option<Uuid>,
    uploaded_at: OffsetDateTime,
}

impl From<NodeReleaseRow> for NodeReleaseDbRecord {
    fn from(r: NodeReleaseRow) -> Self {
        Self {
            version: r.version,
            target_triple: r.target_triple,
            filename: r.filename,
            sha256: r.sha256,
            size_bytes: r.size_bytes.max(0) as u64,
            object_key: r.object_key,
            uploaded_by: r.uploaded_by,
            uploaded_at: r.uploaded_at,
        }
    }
}

/// Insert or replace a controller-hosted release metadata row.
pub async fn upsert_node_release(db: &Db, rec: &NodeReleaseDbRecord) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO node_releases
            (version, target_triple, filename, sha256, size_bytes, object_key, uploaded_by, uploaded_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (version, target_triple) DO UPDATE SET
            filename = EXCLUDED.filename,
            sha256 = EXCLUDED.sha256,
            size_bytes = EXCLUDED.size_bytes,
            object_key = EXCLUDED.object_key,
            uploaded_by = EXCLUDED.uploaded_by,
            uploaded_at = EXCLUDED.uploaded_at",
    )
    .bind(&rec.version)
    .bind(&rec.target_triple)
    .bind(&rec.filename)
    .bind(&rec.sha256)
    .bind(rec.size_bytes as i64)
    .bind(&rec.object_key)
    .bind(rec.uploaded_by)
    .bind(rec.uploaded_at)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Fetch one controller-hosted release metadata row by `(version, target_triple)`.
pub async fn get_node_release(
    db: &Db,
    version: &str,
    target_triple: &str,
) -> LabResult<Option<NodeReleaseDbRecord>> {
    sqlx::query_as::<_, NodeReleaseRow>(
        "SELECT * FROM node_releases WHERE version = $1 AND target_triple = $2",
    )
    .bind(version)
    .bind(target_triple)
    .fetch_optional(db)
    .await
    .db()?
    .map(NodeReleaseDbRecord::from)
    .pipe_ok()
}

/// List all controller-hosted signed releases, newest upload first.
pub async fn list_node_releases(db: &Db) -> LabResult<Vec<NodeReleaseAsset>> {
    let rows = sqlx::query_as::<_, NodeReleaseRow>(
        "SELECT * FROM node_releases ORDER BY uploaded_at DESC, version DESC, target_triple ASC",
    )
    .fetch_all(db)
    .await
    .db()?;
    Ok(rows
        .into_iter()
        .map(|r| NodeReleaseDbRecord::from(r).to_api())
        .collect())
}

/// Delete a controller-hosted release metadata row and return it if it existed.
pub async fn delete_node_release(
    db: &Db,
    version: &str,
    target_triple: &str,
) -> LabResult<Option<NodeReleaseDbRecord>> {
    let row = sqlx::query_as::<_, NodeReleaseRow>(
        "DELETE FROM node_releases WHERE version = $1 AND target_triple = $2 RETURNING *",
    )
    .bind(version)
    .bind(target_triple)
    .fetch_optional(db)
    .await
    .db()?;
    Ok(row.map(NodeReleaseDbRecord::from))
}

trait PipeOk: Sized {
    fn pipe_ok(self) -> LabResult<Self> {
        Ok(self)
    }
}

impl<T> PipeOk for Option<T> {}
