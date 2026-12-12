//! PostgreSQL (`cua_trajectory_events`) and paired `JSONL` sidecar persistence + redaction.

use lab_core::{LabError, LabResult, TrajectoryEvent};
use sqlx::FromRow;
use sqlx::types::Json;
use tokio::io::AsyncWriteExt as _;
use uuid::Uuid;

use crate::api::recordings::trajectory_file_path;
use crate::auth::CurrentUser;
use crate::db::{self, DbExt};
use crate::services::machines::load_visible;
use crate::state::AppState;

/// Default number of events returned by `GET /api/recordings/{id}/trajectory`.
pub const DEFAULT_RECORDING_TRAJECTORY_LIMIT: u32 = 1000;
/// Maximum number of events returned by `GET /api/recordings/{id}/trajectory`.
pub const MAX_RECORDING_TRAJECTORY_LIMIT: u32 = 5000;
/// Default number of events returned by `GET /api/machines/{id}/trajectory`.
pub const DEFAULT_MACHINE_TRAJECTORY_LIMIT: u32 = 200;
/// Maximum number of events returned by `GET /api/machines/{id}/trajectory`.
pub const MAX_MACHINE_TRAJECTORY_LIMIT: u32 = 2000;

/// Input payload for appending a new [`TrajectoryEvent`] via [`append_event`].
#[derive(Debug, Clone)]
pub struct NewTrajectoryEvent {
    /// Machine the action targeted.
    pub machine_id: Uuid,
    /// Acting user login or non-secret API token prefix (never raw token secrets).
    pub actor: String,
    /// Tool or API operation name (e.g. `"guest_act"`, `"guest_type_secret"`, `"verify_runbook"`).
    pub tool: String,
    /// Optional caller-supplied intent narrative.
    pub intent: Option<String>,
    /// Redacted argument summary (sensitive keys are scrubbed defensively before storage).
    pub args_redacted: serde_json::Value,
    /// Whether the framebuffer visually settled after this step, when observed.
    pub settled: Option<bool>,
    /// Fraction of pixels changed (`0.0..=1.0`), when observed.
    pub changed_ratio: Option<f32>,
    /// Pre-action perceptual frame hash, when captured.
    pub pre_hash: Option<String>,
    /// Post-action perceptual frame hash, when captured.
    pub post_hash: Option<String>,
    /// Error message if the operation failed.
    pub error: Option<String>,
}

/// Defensively redact any sensitive keys from an `args_redacted` JSON payload before storage.
pub(super) fn sanitize_args_redacted(val: &mut serde_json::Value) {
    const SENSITIVE_KEYS: &[&str] = &[
        "password",
        "secret",
        "secret_value",
        "plaintext",
        "token",
        "ciphertext",
        "text",
        "clipboard",
    ];
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let lower = k.to_ascii_lowercase();
                if SENSITIVE_KEYS.iter().any(|s| lower == *s) {
                    *v = serde_json::Value::String("<redacted>".into());
                } else {
                    sanitize_args_redacted(v);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                sanitize_args_redacted(item);
            }
        }
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {}
    }
}

/// Append one [`TrajectoryEvent`] for `input.machine_id` to PostgreSQL (`cua_trajectory_events`)
/// and, when a `.guac` recording is active on that machine, to its paired `.jsonl` sidecar file.
///
/// Automatically resolves `(recording_id, guac_offset_ms)` from [`crate::console::ActiveConsoles`].
///
/// # Errors
///
/// Returns a database error if inserting the trajectory row fails.
pub async fn append_event(st: &AppState, input: NewTrajectoryEvent) -> LabResult<TrajectoryEvent> {
    let active_rec = st.active_consoles.active_recording_for(input.machine_id);
    let (recording_id, guac_offset_ms) = match active_rec {
        Some((rid, offset_ms)) => (Some(rid), Some(offset_ms)),
        None => (None, None),
    };

    let created_at = db::now();
    let ts_ms = i64::try_from(created_at.unix_timestamp_nanos() / 1_000_000).unwrap_or(0);

    let mut args_redacted = input.args_redacted;
    sanitize_args_redacted(&mut args_redacted);

    let guac_offset_i64 = guac_offset_ms.and_then(|v| i64::try_from(v).ok());

    // Allocate the next monotonic 1-based sequence number atomically in PostgreSQL:
    // scoped per `recording_id` when recording, or per `machine_id` otherwise.
    // Under PostgreSQL READ COMMITTED, concurrent INSERTs using `MAX(seq) + 1` would race
    // and emit duplicate `seq` values unless serialized via a transaction-scoped advisory lock.
    let lock_key = trajectory_seq_lock_key(recording_id, input.machine_id);
    let mut tx = st.db.begin().await.db()?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(lock_key)
        .execute(&mut *tx)
        .await
        .db()?;
    let seq_i64: i64 = if let Some(rid) = recording_id {
        sqlx::query_scalar(
            "INSERT INTO cua_trajectory_events
                (machine_id, recording_id, seq, ts_ms, guac_offset_ms, actor, tool, intent,
                 args_redacted, settled, changed_ratio, pre_hash, post_hash, error, created_at)
             VALUES (
                $1, $2,
                (SELECT COALESCE(MAX(seq), 0) + 1 FROM cua_trajectory_events WHERE recording_id = $2),
                $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14
             )
             RETURNING seq",
        )
        .bind(input.machine_id)
        .bind(rid)
        .bind(ts_ms)
        .bind(guac_offset_i64)
        .bind(&input.actor)
        .bind(&input.tool)
        .bind(input.intent.as_deref())
        .bind(Json(&args_redacted))
        .bind(input.settled)
        .bind(input.changed_ratio)
        .bind(input.pre_hash.as_deref())
        .bind(input.post_hash.as_deref())
        .bind(input.error.as_deref())
        .bind(created_at)
        .fetch_one(&mut *tx)
        .await
        .db()?
    } else {
        sqlx::query_scalar(
            "INSERT INTO cua_trajectory_events
                (machine_id, recording_id, seq, ts_ms, guac_offset_ms, actor, tool, intent,
                 args_redacted, settled, changed_ratio, pre_hash, post_hash, error, created_at)
             VALUES (
                $1, NULL,
                (SELECT COALESCE(MAX(seq), 0) + 1 FROM cua_trajectory_events
                 WHERE machine_id = $1 AND recording_id IS NULL),
                $2, NULL, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12
             )
             RETURNING seq",
        )
        .bind(input.machine_id)
        .bind(ts_ms)
        .bind(&input.actor)
        .bind(&input.tool)
        .bind(input.intent.as_deref())
        .bind(Json(&args_redacted))
        .bind(input.settled)
        .bind(input.changed_ratio)
        .bind(input.pre_hash.as_deref())
        .bind(input.post_hash.as_deref())
        .bind(input.error.as_deref())
        .bind(created_at)
        .fetch_one(&mut *tx)
        .await
        .db()?
    };
    tx.commit().await.db()?;

    let event = TrajectoryEvent {
        seq: u64::try_from(seq_i64).unwrap_or(1),
        ts_ms,
        guac_offset_ms,
        actor: input.actor,
        tool: input.tool,
        intent: input.intent,
        args_redacted,
        settled: input.settled,
        changed_ratio: input.changed_ratio,
        pre_hash: input.pre_hash,
        post_hash: input.post_hash,
        error: input.error,
    };

    if let Some(rid) = recording_id {
        append_jsonl_sidecar(st, rid, &event).await;
    }

    Ok(event)
}

fn trajectory_seq_lock_key(recording_id: Option<Uuid>, machine_id: Uuid) -> i64 {
    let (tag, id) = match recording_id {
        Some(rid) => (0x5452_4A52_u64, rid),   // "TRJR"
        None => (0x5452_4A4D_u64, machine_id), // "TRJM"
    };
    let b = id.as_bytes();
    let hi = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    let lo = u64::from_be_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]);
    (hi ^ lo ^ tag.rotate_left(32)) as i64
}

async fn append_jsonl_sidecar(st: &AppState, recording_id: Uuid, event: &TrajectoryEvent) {
    let path = trajectory_file_path(st, recording_id);
    if let Some(parent) = path.parent()
        && let Err(e) = tokio::fs::create_dir_all(parent).await
    {
        tracing::warn!(error = %e, recording_id = %recording_id, "failed to create recordings dir for trajectory sidecar");
        return;
    }
    let Ok(mut line) = serde_json::to_string(event) else {
        return;
    };
    line.push('\n');
    match tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await
    {
        Ok(mut f) => {
            if let Err(e) = f.write_all(line.as_bytes()).await {
                tracing::warn!(error = %e, path = %path.display(), "failed to append trajectory JSONL line");
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "failed to open trajectory JSONL sidecar");
        }
    }
}

#[derive(FromRow)]
struct TrajectoryRow {
    seq: i64,
    ts_ms: i64,
    guac_offset_ms: Option<i64>,
    actor: String,
    tool: String,
    intent: Option<String>,
    args_redacted: Json<serde_json::Value>,
    settled: Option<bool>,
    changed_ratio: Option<f32>,
    pre_hash: Option<String>,
    post_hash: Option<String>,
    error: Option<String>,
}

impl From<TrajectoryRow> for TrajectoryEvent {
    fn from(r: TrajectoryRow) -> Self {
        Self {
            seq: u64::try_from(r.seq).unwrap_or(0),
            ts_ms: r.ts_ms,
            guac_offset_ms: r.guac_offset_ms.and_then(|v| u64::try_from(v).ok()),
            actor: r.actor,
            tool: r.tool,
            intent: r.intent,
            args_redacted: r.args_redacted.0,
            settled: r.settled,
            changed_ratio: r.changed_ratio,
            pre_hash: r.pre_hash,
            post_hash: r.post_hash,
            error: r.error,
        }
    }
}

/// List trajectory events paired with a recording (`GET /api/recordings/{id}/trajectory`).
///
/// # Errors
///
/// Returns `NotFound` if the recording or machine does not exist, or `Forbidden` if the caller's
/// API token `machine_prefix` / imported-VM rule denies access.
pub async fn list_recording_trajectory(
    st: &AppState,
    user: &CurrentUser,
    recording_id: Uuid,
    limit: Option<u32>,
) -> LabResult<Vec<TrajectoryEvent>> {
    let (rec, _) = db::get_recording(&st.db, recording_id)
        .await?
        .ok_or_else(|| LabError::not_found("That recording"))?;
    let _m = load_visible(st, user, rec.machine_id).await?;

    let capped = i64::from(
        limit
            .unwrap_or(DEFAULT_RECORDING_TRAJECTORY_LIMIT)
            .clamp(1, MAX_RECORDING_TRAJECTORY_LIMIT),
    );
    let rows: Vec<TrajectoryRow> = sqlx::query_as(
        "SELECT seq, ts_ms, guac_offset_ms, actor, tool, intent, args_redacted,
                settled, changed_ratio, pre_hash, post_hash, error
         FROM cua_trajectory_events
         WHERE recording_id = $1
         ORDER BY seq ASC, id ASC
         LIMIT $2",
    )
    .bind(recording_id)
    .bind(capped)
    .fetch_all(&st.db)
    .await
    .db()?;

    Ok(rows.into_iter().map(TrajectoryEvent::from).collect())
}

/// List recent trajectory events for `machine_id` in chronological order
/// (`GET /api/machines/{id}/trajectory`).
///
/// Sequence numbers (`seq`) are numbered monotonically (`1..=N`) across the machine's combined
/// stream (both unrecorded and recorded events) so `seq` never resets to `1` at recording
/// boundaries. When `limit` truncates to the most recent `k` events, their machine-wide ordinal
/// sequence numbers (`(N - k + 1)..=N`) are preserved in chronological order.
///
/// # Errors
///
/// Returns `NotFound` if the machine does not exist, or `Forbidden` if token restrictions deny access.
pub async fn list_machine_trajectory(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    limit: Option<u32>,
) -> LabResult<Vec<TrajectoryEvent>> {
    let m = load_visible(st, user, machine_id).await?;
    let capped = i64::from(
        limit
            .unwrap_or(DEFAULT_MACHINE_TRAJECTORY_LIMIT)
            .clamp(1, MAX_MACHINE_TRAJECTORY_LIMIT),
    );
    let rows: Vec<TrajectoryRow> = sqlx::query_as(
        "SELECT seq, ts_ms, guac_offset_ms, actor, tool, intent, args_redacted,
                settled, changed_ratio, pre_hash, post_hash, error
         FROM (
             SELECT id,
                    ROW_NUMBER() OVER (ORDER BY id ASC) AS seq,
                    ts_ms, guac_offset_ms, actor, tool, intent, args_redacted,
                    settled, changed_ratio, pre_hash, post_hash, error
             FROM cua_trajectory_events
             WHERE machine_id = $1
             ORDER BY id DESC
             LIMIT $2
         ) recent
         ORDER BY id ASC",
    )
    .bind(m.id)
    .bind(capped)
    .fetch_all(&st.db)
    .await
    .db()?;

    Ok(rows.into_iter().map(TrajectoryEvent::from).collect())
}

pub(super) async fn has_trajectory_events(st: &AppState, recording_id: Uuid) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM cua_trajectory_events WHERE recording_id = $1)",
    )
    .bind(recording_id)
    .fetch_one(&st.db)
    .await
    .unwrap_or(false)
}
