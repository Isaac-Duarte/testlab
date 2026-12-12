//! Headless background `.guac` session recorder lifecycle (`start`, `stop`, and finalization).

use std::path::PathBuf;
use std::time::Duration;

use lab_core::{ConsoleProtocol, ConsoleRecording, LabError, LabResult, StorageKind};
use lab_guac::{ClientInfo, HeadlessRecordingConfig, RecordingControl, RecordingTarget};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use uuid::Uuid;

use super::store::has_trajectory_events;
use super::{HeadlessSessionHandle, actor_label};
use crate::api::console::{add_guest_credentials, pick_endpoint};
use crate::api::recordings::recording_file_path;
use crate::auth::CurrentUser;
use crate::db;
use crate::services::guest::load_running_guest;
use crate::services::machines::{audit, load_usable, node_for_machine};
use crate::state::AppState;

/// Minimum free disk space required on `data_dir` before starting a headless `.guac` recording.
const HEADLESS_RECORDING_PREFLIGHT_BYTES: u64 = 64 * 1024 * 1024;
/// Timeout for `guacd` TCP connect and handshake.
const HEADLESS_GUACD_TIMEOUT: Duration = Duration::from_secs(15);
/// Single-use accept window for lazy remote [`lab_node::TcpBridge`].
const HEADLESS_BRIDGE_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time `stop_headless_recording` waits for the background task to flush & finalize.
const HEADLESS_STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Start a headless background read-only `.guac` recording on `machine_id` and synchronize
/// subsequent [`lab_core::TrajectoryEvent`] writes with its monotonic `elapsed_ms()` clock.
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
