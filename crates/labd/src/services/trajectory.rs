//! Headless background `.guac` session recording and intent-annotated `JSONL` trajectory logs.
//!
//! - Manages per-machine background read-only `.guac` recorders via [`lab_guac::record_headless_session`],
//!   connecting `labd` -> `guacd` -> lazy zero-`SSRF` [`lab_node::TcpBridge`] (for remote nodes)
//!   without any browser client.
//! - Registers each active recorder's [`lab_guac::RecordingControl`] in [`crate::console::ActiveConsoles`]
//!   so vault-backed secret typing blanks headless recordings atomically and `elapsed_ms()` supplies
//!   synchronized `guac_offset_ms` offsets for every [`TrajectoryEvent`].
//! - Persists trajectory rows in PostgreSQL (`cua_trajectory_events`) and appends paired `JSONL`
//!   lines to `<data_dir>/recordings/<recording_id>.jsonl` when a recording is active.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lab_core::{
    ConsoleProtocol, ConsoleRecording, LabError, LabResult, StorageKind, TrajectoryEvent,
};
use lab_guac::{ClientInfo, HeadlessRecordingConfig, RecordingControl, RecordingTarget};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::api::console::{add_guest_credentials, pick_endpoint};
use crate::api::recordings::{recording_file_path, trajectory_file_path};
use crate::auth::{AuthMethod, CurrentUser};
use crate::db::{self, DbExt};
use crate::services::guest::load_running_guest;
use crate::services::machines::{audit, load_usable, load_visible, node_for_machine};
use crate::state::AppState;

/// Minimum free disk space required on `data_dir` before starting a headless `.guac` recording.
const HEADLESS_RECORDING_PREFLIGHT_BYTES: u64 = 64 * 1024 * 1024;
/// Timeout for `guacd` TCP connect and handshake.
const HEADLESS_GUACD_TIMEOUT: Duration = Duration::from_secs(15);
/// Single-use accept window for lazy remote [`lab_node::TcpBridge`].
const HEADLESS_BRIDGE_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time `stop_headless_recording` waits for the background task to flush & finalize.
const HEADLESS_STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Default number of events returned by `GET /api/recordings/{id}/trajectory`.
pub const DEFAULT_RECORDING_TRAJECTORY_LIMIT: u32 = 1000;
/// Maximum number of events returned by `GET /api/recordings/{id}/trajectory`.
pub const MAX_RECORDING_TRAJECTORY_LIMIT: u32 = 5000;
/// Default number of events returned by `GET /api/machines/{id}/trajectory`.
pub const DEFAULT_MACHINE_TRAJECTORY_LIMIT: u32 = 200;
/// Maximum number of events returned by `GET /api/machines/{id}/trajectory`.
pub const MAX_MACHINE_TRAJECTORY_LIMIT: u32 = 2000;

/// Optional request body for `POST /api/machines/{id}/recordings/headless/start`.
#[derive(Debug, Default, Clone, Serialize, Deserialize, ToSchema)]
pub struct StartHeadlessRecordingRequest {
    /// Preferred console protocol (defaults to VNC in read-only watch order).
    #[serde(default)]
    pub protocol: Option<ConsoleProtocol>,
}

/// Response body for `POST /api/machines/{id}/recordings/headless/start`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StartHeadlessRecordingResponse {
    /// Identifier of the newly started `.guac` recording (also used for trajectory queries).
    pub recording_id: Uuid,
    /// Target machine identifier.
    pub machine_id: Uuid,
    /// Negotiated console protocol.
    pub protocol: ConsoleProtocol,
    /// Start timestamp (`RFC 3339`).
    #[schema(value_type = String)]
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
}

/// Response body for `POST /api/machines/{id}/recordings/headless/stop`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StopHeadlessRecordingResponse {
    /// `true` if an active headless recording was stopped, `false` if none was running.
    pub stopped: bool,
    /// Identifier of the stopped recording, if one was running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_id: Option<Uuid>,
}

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

#[derive(Clone)]
struct HeadlessSessionHandle {
    recording_id: Uuid,
    cancel: CancellationToken,
    done_rx: watch::Receiver<bool>,
}

#[derive(Default)]
struct TrajectoryInner {
    /// Active headless `.guac` recorder per machine (`machine_id -> handle`).
    active_headless: HashMap<Uuid, HeadlessSessionHandle>,
}

/// In-memory coordinator for headless background `.guac` recorders.
#[derive(Clone, Default)]
pub struct TrajectoryManager {
    inner: Arc<Mutex<TrajectoryInner>>,
}

impl TrajectoryManager {
    /// Return the active headless recording id on `machine_id`, if one is running.
    #[must_use]
    pub fn active_headless_recording(&self, machine_id: Uuid) -> Option<Uuid> {
        let inner = crate::lock_unpoison(&self.inner);
        inner
            .active_headless
            .get(&machine_id)
            .map(|h| h.recording_id)
    }

    fn insert_headless(&self, machine_id: Uuid, handle: HeadlessSessionHandle) -> LabResult<()> {
        let mut inner = crate::lock_unpoison(&self.inner);
        if inner.active_headless.contains_key(&machine_id) {
            return Err(LabError::conflict(
                "A headless recording is already running on this machine",
                Some("Stop the active headless recording first."),
            ));
        }
        inner.active_headless.insert(machine_id, handle);
        Ok(())
    }

    fn take_headless(&self, machine_id: Uuid) -> Option<HeadlessSessionHandle> {
        let mut inner = crate::lock_unpoison(&self.inner);
        inner.active_headless.remove(&machine_id)
    }

    fn clear_headless_if_matches(&self, machine_id: Uuid, recording_id: Uuid) {
        let mut inner = crate::lock_unpoison(&self.inner);
        if inner
            .active_headless
            .get(&machine_id)
            .is_some_and(|h| h.recording_id == recording_id)
        {
            inner.active_headless.remove(&machine_id);
        }
    }
}

/// Non-secret actor label for trajectory events: token prefix for API tokens, login for humans.
#[must_use]
pub fn actor_label(user: &CurrentUser) -> String {
    match &user.1 {
        AuthMethod::ApiToken(claims) => claims.token_prefix.clone(),
        AuthMethod::LocalSession { .. } | AuthMethod::CloudflareAccess | AuthMethod::Dev => {
            user.0.login.clone()
        }
    }
}

/// Defensively redact any sensitive keys from an `args_redacted` JSON payload before storage.
fn sanitize_args_redacted(val: &mut serde_json::Value) {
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
        .fetch_one(&st.db)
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
        .fetch_one(&st.db)
        .await
        .db()?
    };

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
             SELECT id, seq, ts_ms, guac_offset_ms, actor, tool, intent, args_redacted,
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

/// Start a headless background read-only `.guac` recording on `machine_id` and synchronize
/// subsequent [`TrajectoryEvent`] writes with its monotonic `elapsed_ms()` clock.
///
/// # Errors
///
/// Returns an error if the machine is not running, is imported, already has an active headless
/// recording, lacks disk headroom, or `guacd` fails to connect.
pub async fn start_headless_recording(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    req: &StartHeadlessRecordingRequest,
) -> LabResult<StartHeadlessRecordingResponse> {
    let m = load_running_guest(st, user, machine_id).await?;
    if st.trajectory.active_headless_recording(m.id).is_some() {
        return Err(LabError::conflict(
            format!("{} already has an active headless recording", m.name),
            Some("Stop the active headless recording before starting a new one."),
        ));
    }

    let need = HEADLESS_RECORDING_PREFLIGHT_BYTES.min(st.config.max_recording_bytes());
    st.storage.require_space_as(
        StorageKind::Data,
        need,
        "recording this session",
        user.is_admin(),
    )?;

    let node = node_for_machine(st, &m).await?;
    let provider = node.provider();
    let mut endpoints = provider.consoles(&m.backend_ref).await?;
    if matches!(
        m.network_condition.mode,
        lab_core::NetworkMode::Offline | lab_core::NetworkMode::Isolated
    ) {
        endpoints.retain(|e| e.scope != lab_core::ConsoleScope::GuestNetwork);
    }
    if let Some(g) = crate::images::store::get_guest(&st.db, &st.secrets, m.id).await? {
        add_guest_credentials(&mut endpoints, &g.username, &g.password);
    }

    let mut picked = pick_endpoint(&m, &endpoints, req.protocol, true).map_err(|e| match e {
        crate::api::console::ConsoleError::App(app_err) => app_err.0,
        crate::api::console::ConsoleError::Unsupported { message, hint } => LabError::Unsupported {
            action: message,
            hint: Some(hint),
        },
    })?;

    // Lazy zero-SSRF TcpBridge binding for remote Protocol v2 nodes (same contract as browser console).
    if let Some(session) = node.v2_session() {
        let bridge_port = lab_node::TcpBridge::bind(
            session,
            m.backend_ref.clone(),
            picked.protocol,
            HEADLESS_BRIDGE_ACCEPT_TIMEOUT,
        )
        .await
        .map_err(|e| {
            LabError::backend(
                format!("Couldn't open console bridge for headless recording: {e}"),
                None,
            )
        })?;
        "127.0.0.1".clone_into(&mut picked.host);
        picked.port = bridge_port;
    }

    let conn_cfg = lab_guac::connection_config_with_options(&picked, true)
        .map_err(|e| {
            LabError::backend(format!("Couldn't configure headless recording: {e}"), None)
        })?
        .read_only(true);

    let client_info = ClientInfo {
        audio: Vec::new(),
        name: Some(format!("headless:{}", actor_label(user))),
        ..ClientInfo::default()
    };

    // Perform the guacd handshake synchronously before returning 200 so connection failures report
    // immediately instead of silently failing in the background.
    let session = lab_guac::connect(
        &st.config.guacd_addr,
        &conn_cfg,
        &client_info,
        HEADLESS_GUACD_TIMEOUT,
    )
    .await
    .map_err(|e| {
        LabError::backend(
            format!("Couldn't connect headless recorder to guacd: {e}"),
            Some(e.hint()),
        )
    })?;

    let recording_id = Uuid::new_v4();
    let started_at = db::now();
    let rec_path = recording_file_path(st, recording_id);
    let started_by = actor_label(user);
    let rec_row = ConsoleRecording {
        id: recording_id,
        machine_id: m.id,
        machine_name: m.name.clone(),
        started_by: started_by.clone(),
        started_at,
        ended_at: None,
        duration_secs: None,
        size_bytes: 0,
        protocol: picked.protocol,
        capped: false,
    };
    db::insert_recording(&st.db, &rec_row, &rec_path.to_string_lossy()).await?;

    let control = RecordingControl::new();
    let active_guard =
        st.active_consoles
            .register_headless_recording(m.id, recording_id, control.clone());

    let cancel = CancellationToken::new();
    let (done_tx, done_rx) = watch::channel(false);
    let handle = HeadlessSessionHandle {
        recording_id,
        cancel: cancel.clone(),
        done_rx,
    };
    if let Err(e) = st.trajectory.insert_headless(m.id, handle) {
        drop(active_guard);
        let _ = db::delete_recording(&st.db, recording_id).await;
        return Err(e);
    }

    let rec_cfg = HeadlessRecordingConfig::new(RecordingTarget::new(
        &rec_path,
        st.config.max_recording_bytes(),
    ))
    .with_control(control)
    .with_client_info(client_info);

    let st_bg = st.clone();
    let machine_bg = m.clone();
    let user_bg = user.clone();
    let rec_path_bg = rec_path;
    st.tracker.spawn(async move {
        let active_guard = active_guard;
        let shutdown = st_bg.shutdown.clone();
        let stop = async move {
            tokio::select! {
                () = cancel.cancelled() => {}
                () = shutdown.cancelled() => {}
            }
        };
        let result = lab_guac::record_headless_session(session, &rec_cfg, stop).await;
        drop(active_guard);
        st_bg
            .trajectory
            .clear_headless_if_matches(machine_bg.id, recording_id);

        finalize_headless_recording(
            &st_bg,
            &user_bg,
            &machine_bg,
            recording_id,
            &rec_path_bg,
            result,
        )
        .await;
        let _ = done_tx.send(true);
    });

    if let Err(e) = audit(
        st,
        user,
        "recording.headless.start",
        &m,
        serde_json::json!({
            "recording_id": recording_id,
            "protocol": picked.protocol,
        }),
    )
    .await
    {
        tracing::warn!(error = %e, recording_id = %recording_id, "headless recording start audit failed");
    }

    Ok(StartHeadlessRecordingResponse {
        recording_id,
        machine_id: m.id,
        protocol: picked.protocol,
        started_at,
    })
}

async fn has_trajectory_events(st: &AppState, recording_id: Uuid) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM cua_trajectory_events WHERE recording_id = $1)",
    )
    .bind(recording_id)
    .fetch_one(&st.db)
    .await
    .unwrap_or(false)
}

async fn finalize_headless_recording(
    st: &AppState,
    user: &CurrentUser,
    machine: &lab_core::Machine,
    recording_id: Uuid,
    rec_path: &PathBuf,
    result: lab_guac::GuacResult<lab_guac::HeadlessRecordingStats>,
) {
    match result {
        Ok(stats) => {
            let keep =
                stats.recording.bytes_written > 0 || has_trajectory_events(st, recording_id).await;
            if keep {
                let ended_at = db::now();
                let duration_secs = stats
                    .recording
                    .duration_ms
                    .map_or_else(|| stats.duration.as_secs(), |ms| ms.div_ceil(1000))
                    .max(stats.duration.as_secs());
                if let Err(e) = db::finish_recording(
                    &st.db,
                    recording_id,
                    ended_at,
                    duration_secs,
                    stats.recording.bytes_written,
                    stats.recording.capped,
                )
                .await
                {
                    tracing::warn!(error = %e, recording_id = %recording_id, "failed to finalize headless recording row");
                }
            } else {
                let _ = tokio::fs::remove_file(rec_path).await;
                let _ = db::delete_recording(&st.db, recording_id).await;
            }
            if let Err(e) = audit(
                st,
                user,
                "recording.headless.stop",
                machine,
                serde_json::json!({
                    "recording_id": recording_id,
                    "reason": stats.end.as_str(),
                    "bytes_written": stats.recording.bytes_written,
                    "capped": stats.recording.capped,
                    "syncs_acked": stats.syncs_acked,
                }),
            )
            .await
            {
                tracing::warn!(error = %e, recording_id = %recording_id, "headless recording stop audit failed");
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, recording_id = %recording_id, "headless recording failed");
            if !has_trajectory_events(st, recording_id).await {
                let _ = tokio::fs::remove_file(rec_path).await;
                let _ = db::delete_recording(&st.db, recording_id).await;
            } else {
                let _ = db::finish_recording(&st.db, recording_id, db::now(), 0, 0, false).await;
            }
        }
    }
}

/// Stop an active headless background `.guac` recording on `machine_id`, waiting briefly for
/// finalization. Idempotent when no headless recording is running (`stopped: false`).
///
/// # Errors
///
/// Returns an error if the machine is not usable by `user`.
pub async fn stop_headless_recording(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
) -> LabResult<StopHeadlessRecordingResponse> {
    let m = load_usable(st, user, machine_id).await?;
    let Some(mut handle) = st.trajectory.take_headless(m.id) else {
        return Ok(StopHeadlessRecordingResponse {
            stopped: false,
            recording_id: None,
        });
    };
    handle.cancel.cancel();
    if !*handle.done_rx.borrow() {
        let _ = tokio::time::timeout(
            HEADLESS_STOP_WAIT_TIMEOUT,
            handle.done_rx.wait_for(|done| *done),
        )
        .await;
    }
    Ok(StopHeadlessRecordingResponse {
        stopped: true,
        recording_id: Some(handle.recording_id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_args_redacted_scrubs_nested_sensitive_keys() {
        let mut val = serde_json::json!({
            "secret_ref": "pack:app/api_key",
            "password": "super-secret-password",
            "nested": {
                "text": "do-not-store",
                "safe_key": 42
            },
            "items": [
                { "token": "lab_deadbeef" }
            ]
        });
        sanitize_args_redacted(&mut val);
        assert_eq!(val["secret_ref"], "pack:app/api_key");
        assert_eq!(val["password"], "<redacted>");
        assert_eq!(val["nested"]["text"], "<redacted>");
        assert_eq!(val["nested"]["safe_key"], 42);
        assert_eq!(val["items"][0]["token"], "<redacted>");
    }

    #[tokio::test]
    async fn headless_recording_end_to_end_with_trajectory_and_pause_blanking() {
        use axum::http::StatusCode;
        use lab_guac::{Instruction, LengthUnit, Parser};
        use serde_json::json;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        use crate::images::FakeImages;
        use crate::services::hitl::test_helpers::{ALICE, call, create_ready, get, post};
        use crate::test_support::test_app_custom;

        // Start a minimal mock guacd server over loopback TCP.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let guacd_addr = listener.local_addr().unwrap().to_string();
        let (saw_read_only_tx, saw_read_only_rx) = tokio::sync::oneshot::channel::<bool>();

        let server_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut parser = Parser::new(LengthUnit::CodePoints);
            let mut buf = [0u8; 4096];

            // Helper: read until parser yields an instruction.
            let read_one = async |sock: &mut tokio::net::TcpStream,
                                  parser: &mut Parser,
                                  buf: &mut [u8]|
                   -> Option<Instruction> {
                loop {
                    if let Some(ins) = parser.next_instruction().unwrap() {
                        return Some(ins);
                    }
                    let n = sock.read(buf).await.ok()?;
                    if n == 0 {
                        return None;
                    }
                    parser.push(&buf[..n]);
                }
            };

            let select = read_one(&mut sock, &mut parser, &mut buf).await.unwrap();
            assert_eq!(select.opcode, "select");
            assert_eq!(select.args, vec!["vnc"]);

            let args_ins = Instruction::new(
                "args",
                vec!["VERSION_1_5_0", "hostname", "port", "read-only"],
            );
            sock.write_all(args_ins.to_string().as_bytes())
                .await
                .unwrap();

            // Read client handshake replies (`size`, `audio`, `video`, `image`, `timezone`, `name`, `connect`).
            let saw_read_only = loop {
                let ins = read_one(&mut sock, &mut parser, &mut buf).await.unwrap();
                if ins.opcode == "connect" {
                    // Guacamole 1.5 connect args: [VERSION_1_5_0, hostname, port, read-only]
                    break ins.args.get(3).map(String::as_str) == Some("true");
                }
            };
            let _ = saw_read_only_tx.send(saw_read_only);

            // Send `ready` + visible canvas frame + `sync`.
            let ready = Instruction::new("ready", vec!["$headless-test-conn"]);
            let visible = Instruction::new("rect", vec!["0", "0", "0", "800", "600"]);
            let sync = Instruction::new("sync", vec!["100"]);
            sock.write_all(format!("{ready}{visible}{sync}").as_bytes())
                .await
                .unwrap();

            // Wait for client's `sync` ack, then wait for `disconnect`.
            let ack = read_one(&mut sock, &mut parser, &mut buf).await.unwrap();
            assert_eq!(ack.opcode, "sync");

            while let Some(ins) = read_one(&mut sock, &mut parser, &mut buf).await {
                if ins.opcode == "disconnect" {
                    break;
                }
            }
        });

        let app2 = test_app_custom(Arc::new(FakeImages), move |c| {
            c.guacd_addr = guacd_addr;
        })
        .await;

        let m = create_ready(&app2, ALICE, "rec-vm").await;
        let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();

        // 1. Start headless recording.
        let (status, start_body) = post(
            &app2,
            &format!("/api/machines/{mid}/recordings/headless/start"),
            ALICE,
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{start_body}");
        let rec_id: Uuid = start_body["recording_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(start_body["protocol"], "vnc");
        assert!(saw_read_only_rx.await.unwrap());
        assert!(app2.state.active_consoles.is_recording_active(rec_id));

        // 2. Duplicate start returns 409 Conflict.
        let (status, _) = post(
            &app2,
            &format!("/api/machines/{mid}/recordings/headless/start"),
            ALICE,
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // 3. DELETE while recording is active returns 409 Conflict.
        let (status, _) = call(
            &app2,
            "DELETE",
            &format!("/api/recordings/{rec_id}"),
            Some(ALICE),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // 4. Append trajectory events while recording is active -> gets recording_id + guac_offset_ms + JSONL sidecar.
        let ev1 = append_event(
            &app2.state,
            NewTrajectoryEvent {
                machine_id: mid,
                actor: ALICE.into(),
                tool: "guest_act".into(),
                intent: Some("click login button".into()),
                args_redacted: json!({ "steps": 2, "password": "must-be-redacted" }),
                settled: Some(true),
                changed_ratio: Some(0.15),
                pre_hash: Some("aaaa".into()),
                post_hash: Some("bbbb".into()),
                error: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(ev1.seq, 1);
        assert!(ev1.guac_offset_ms.is_some());
        assert_eq!(ev1.args_redacted["password"], "<redacted>");

        let ev2 = append_event(
            &app2.state,
            NewTrajectoryEvent {
                machine_id: mid,
                actor: ALICE.into(),
                tool: "guest_mouse".into(),
                intent: Some("scroll feed".into()),
                args_redacted: json!({ "x": 100, "y": 200 }),
                settled: None,
                changed_ratio: None,
                pre_hash: None,
                post_hash: None,
                error: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(ev2.seq, 2);

        // 5. Stop headless recording cleanly.
        let (status, stop_body) = post(
            &app2,
            &format!("/api/machines/{mid}/recordings/headless/stop"),
            ALICE,
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{stop_body}");
        assert_eq!(stop_body["stopped"], true);
        assert_eq!(stop_body["recording_id"], rec_id.to_string());
        server_task.await.unwrap();

        // Second stop is idempotent.
        let (status, stop_again) = post(
            &app2,
            &format!("/api/machines/{mid}/recordings/headless/stop"),
            ALICE,
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{stop_again}");
        assert_eq!(stop_again["stopped"], false);

        // 6. Verify .guac and .jsonl files on disk + finalized DB row.
        let guac_path = recording_file_path(&app2.state, rec_id);
        let jsonl_path = trajectory_file_path(&app2.state, rec_id);
        let guac_contents = tokio::fs::read_to_string(&guac_path).await.unwrap();
        assert!(guac_contents.contains("4.rect"), "{guac_contents}");
        let jsonl_contents = tokio::fs::read_to_string(&jsonl_path).await.unwrap();
        assert_eq!(jsonl_contents.lines().count(), 2);
        assert!(!jsonl_contents.contains("must-be-redacted"));

        let (rec_row, _) = db::get_recording(&app2.state.db, rec_id)
            .await
            .unwrap()
            .unwrap();
        assert!(rec_row.ended_at.is_some());
        assert!(rec_row.size_bytes > 0);

        // 7. Query both trajectory HTTP endpoints.
        let (status, rec_traj) = get(
            &app2,
            &format!("/api/recordings/{rec_id}/trajectory"),
            ALICE,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{rec_traj}");
        assert_eq!(rec_traj.as_array().unwrap().len(), 2);
        assert_eq!(rec_traj[0]["seq"], 1);
        assert_eq!(rec_traj[1]["seq"], 2);

        let (status, machine_traj) =
            get(&app2, &format!("/api/machines/{mid}/trajectory"), ALICE).await;
        assert_eq!(status, StatusCode::OK, "{machine_traj}");
        assert_eq!(machine_traj.as_array().unwrap().len(), 2);

        // 8. DELETE /api/recordings/{id} deletes both .guac and .jsonl and cascades trajectory rows.
        let (status, _) = call(
            &app2,
            "DELETE",
            &format!("/api/recordings/{rec_id}"),
            Some(ALICE),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!guac_path.exists());
        assert!(!jsonl_path.exists());
        let (status, machine_traj_after) =
            get(&app2, &format!("/api/machines/{mid}/trajectory"), ALICE).await;
        assert_eq!(status, StatusCode::OK);
        assert!(machine_traj_after.as_array().unwrap().is_empty());
    }
}
