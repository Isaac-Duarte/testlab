//! WebSocket-to-`guacd` tunnel lifecycle, live-join fallback, recording persistence, and audit.

use std::path::PathBuf;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use lab_core::{ConsoleProtocol, ConsoleRecording, Machine};
use lab_guac::{
    ClientFrame, GuacError, GuacdSession, RecordingControl, RecordingTarget, RelayConfig,
    RelayStats, ServerFrame, Status,
};
use time::OffsetDateTime;
use uuid::Uuid;

use super::can_open_console;
use super::endpoint::label;
use crate::api::recordings::recording_file_path;
use crate::auth::CurrentUser;
use crate::console::{LiveConsoleEntry, RedeemError, Ticket, TicketTarget};
use crate::db;
use crate::services::machines::{audit, emit_machine};
use crate::state::AppState;

/// Connecting to guacd plus the whole handshake.
const GUACD_TIMEOUT: Duration = Duration::from_secs(15);
/// Tight single-use accept window for a lazily bound remote console [`lab_node::TcpBridge`] (§5.3).
const CONSOLE_BRIDGE_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

async fn connect_guacd(
    st: &AppState,
    target_label: &str,
    ticket: &Ticket,
) -> Result<(GuacdSession<tokio::net::TcpStream>, ConsoleProtocol, bool), GuacError> {
    if let Some((ref conn_id, joined_proto)) = ticket.join_target {
        let join_cfg = lab_guac::join_config(conn_id, ticket.read_only);
        match lab_guac::connect(
            &st.config.guacd_addr,
            &join_cfg,
            &ticket.client,
            GUACD_TIMEOUT,
        )
        .await
        {
            Ok(s) => return Ok((s, joined_proto, true)),
            Err(GuacError::Closed(_) | GuacError::Upstream { .. }) => {
                // Primary session ended between ticket issue and WS upgrade: fall back to a fresh
                // read-only connection so watching still succeeds cleanly.
                tracing::debug!(
                    target = target_label,
                    conn_id,
                    "console: join target closed; opening fresh read-only connection"
                );
            }
            Err(e) => return Err(e),
        }
    }
    // Lazy TcpBridge binding (§5.3): for remote Protocol v2 nodes, bind a single-use loopback
    // listener right before dialing guacd so POST /api/machines/{id}/console never leaks sockets.
    let mut endpoint = ticket.endpoint.clone();
    if let Some(node) = st.nodes.get(&ticket.node_id)
        && let Some(session) = node.v2_session()
    {
        let bridge_port = lab_node::TcpBridge::bind(
            session,
            ticket.backend_ref.clone(),
            endpoint.protocol,
            CONSOLE_BRIDGE_ACCEPT_TIMEOUT,
        )
        .await
        .map_err(|e| GuacError::Upstream {
            status: Status::UpstreamError.code(),
            message: e.to_string(),
        })?;
        "127.0.0.1".clone_into(&mut endpoint.host);
        endpoint.port = bridge_port;
    }

    let cfg = lab_guac::connection_config_with_options(&endpoint, ticket.read_only)?;
    let session =
        lab_guac::connect(&st.config.guacd_addr, &cfg, &ticket.client, GUACD_TIMEOUT).await?;
    Ok((session, endpoint.protocol, false))
}

async fn start_recording_row(
    st: &AppState,
    user: &CurrentUser,
    m: &Machine,
    ticket: &Ticket,
    protocol: ConsoleProtocol,
    started_at: OffsetDateTime,
) -> Option<(Uuid, PathBuf)> {
    if !ticket.record {
        return None;
    }
    let rec_id = ticket.recording_id.unwrap_or_else(Uuid::new_v4);
    let rec_path = recording_file_path(st, rec_id);
    let rec_row = ConsoleRecording {
        id: rec_id,
        machine_id: m.id,
        machine_name: m.name.clone(),
        started_by: user.0.login.clone(),
        started_at,
        ended_at: None,
        duration_secs: None,
        size_bytes: 0,
        protocol,
        capped: false,
    };
    match db::insert_recording(&st.db, &rec_row, &rec_path.to_string_lossy()).await {
        Ok(()) => Some((rec_id, rec_path)),
        Err(e) => {
            tracing::warn!(
                machine = %m.name,
                error = %e,
                "console: failed to insert recording row; continuing unrecorded"
            );
            None
        }
    }
}

async fn finalize_recording(
    st: &AppState,
    recording_setup: Option<(Uuid, PathBuf)>,
    stats: &RelayStats,
) {
    let Some((rec_id, rec_path)) = recording_setup else {
        return;
    };
    match &stats.recording {
        Some(outcome) if outcome.bytes_written > 0 => {
            let ended_at = db::now();
            let duration_secs = outcome
                .duration_ms
                .map_or_else(|| stats.duration.as_secs(), |ms| ms.div_ceil(1000))
                .max(stats.duration.as_secs());
            if let Err(e) = db::finish_recording(
                &st.db,
                rec_id,
                ended_at,
                duration_secs,
                outcome.bytes_written,
                outcome.capped,
            )
            .await
            {
                tracing::warn!(
                    error = %e,
                    recording_id = %rec_id,
                    "console: failed to finalize recording row"
                );
            }
        }
        _ => {
            let _ = tokio::fs::remove_file(&rec_path).await;
            let _ = db::delete_recording(&st.db, rec_id).await;
        }
    }
}

enum ResolvedTarget {
    Machine(Box<Machine>),
    BuildJob { job_id: Uuid, label: String },
}

impl ResolvedTarget {
    fn display_label(&self) -> &str {
        match self {
            Self::Machine(m) => &m.name,
            Self::BuildJob { label, .. } => label,
        }
    }

    const fn session_key(&self) -> Uuid {
        match self {
            Self::Machine(m) => m.id,
            Self::BuildJob { job_id, .. } => *job_id,
        }
    }
}

pub(super) async fn run_tunnel(
    st: AppState,
    user: CurrentUser,
    ticket: Result<Ticket, RedeemError>,
    socket: WebSocket,
) {
    let (sink, stream) = socket.split();
    let mut tx = sink.with(|f: ServerFrame| {
        futures_util::future::ready(Ok::<_, axum::Error>(match f {
            ServerFrame::Text(t) => Message::Text(t.into()),
            ServerFrame::Close { code, reason } => Message::Close(Some(CloseFrame {
                code,
                reason: reason.into(),
            })),
        }))
    });
    let rx = stream.map(|m| match m {
        Ok(Message::Text(t)) => ClientFrame::Text(t.as_str().to_owned()),
        Ok(Message::Binary(_)) => ClientFrame::Binary,
        Ok(Message::Close(_)) | Err(_) => ClientFrame::Close,
        Ok(Message::Ping(_) | Message::Pong(_)) => ClientFrame::Other,
    });

    let ticket = match ticket {
        Ok(t) if t.user_id == user.0.id => t,
        Ok(_) => {
            return lab_guac::reject(
                &mut tx,
                Status::ClientForbidden,
                "This console link was made for someone else.",
            )
            .await;
        }
        Err(RedeemError::Expired) => {
            return lab_guac::reject(
                &mut tx,
                Status::ClientUnauthorized,
                "This console link has expired. Open the console again.",
            )
            .await;
        }
        Err(RedeemError::Unknown) => {
            return lab_guac::reject(
                &mut tx,
                Status::ClientUnauthorized,
                "This console link isn't valid (each link works once). Open the console again.",
            )
            .await;
        }
    };
    // Re-check: the machine or build VM may have gone, or permissions changed, since the token was issued.
    let target = match &ticket.target {
        TicketTarget::Machine(machine_id) => match db::get_machine(&st.db, *machine_id).await {
            Ok(Some(m)) if can_open_console(&user, &m) => ResolvedTarget::Machine(Box::new(m)),
            Ok(Some(_)) => {
                return lab_guac::reject(
                    &mut tx,
                    Status::ClientForbidden,
                    "You can no longer open this machine's console.",
                )
                .await;
            }
            Ok(None) => {
                return lab_guac::reject(
                    &mut tx,
                    Status::ResourceNotFound,
                    "This machine no longer exists.",
                )
                .await;
            }
            Err(e) => {
                tracing::error!(error = %e, "console: loading machine failed");
                return lab_guac::reject(
                    &mut tx,
                    Status::ServerError,
                    "Something went wrong inside labd.",
                )
                .await;
            }
        },
        TicketTarget::BuildJob { job_id, label } => {
            if !user.is_admin() {
                return lab_guac::reject(
                    &mut tx,
                    Status::ClientForbidden,
                    "Only admins can view image build consoles.",
                )
                .await;
            }
            match db::get_active_build_vm_by_job(&st.db, *job_id).await {
                Ok(Some((node_id, vm_name)))
                    if node_id == ticket.node_id && vm_name == ticket.backend_ref =>
                {
                    ResolvedTarget::BuildJob {
                        job_id: *job_id,
                        label: label.clone(),
                    }
                }
                Ok(_) => {
                    return lab_guac::reject(
                        &mut tx,
                        Status::ResourceNotFound,
                        "This build machine is no longer running.",
                    )
                    .await;
                }
                Err(e) => {
                    tracing::error!(error = %e, %job_id, "console: loading active build VM failed");
                    return lab_guac::reject(
                        &mut tx,
                        Status::ServerError,
                        "Something went wrong inside labd.",
                    )
                    .await;
                }
            }
        }
    };

    let (session, protocol, joined) = match connect_guacd(&st, target.display_label(), &ticket)
        .await
    {
        Ok(ok) => ok,
        Err(e) => {
            let proto = ticket
                .join_target
                .as_ref()
                .map_or(ticket.endpoint.protocol, |(_, p)| *p);
            tracing::warn!(target = target.display_label(), protocol = label(proto), error = %e, "console: guacd handshake failed");
            let status = match &e {
                GuacError::Connect { .. } => Status::UpstreamNotFound,
                GuacError::Timeout(_) => Status::UpstreamTimeout,
                GuacError::ProtocolUnavailable { .. } | GuacError::Unsupported { .. } => {
                    Status::Unsupported
                }
                _ => Status::UpstreamError,
            };
            let message = match &e {
                GuacError::Connect { .. } => {
                    format!("The console service (guacd) isn't reachable. {}", e.hint())
                }
                _ => format!("Couldn't open the console: {e}. {}", e.hint()),
            };
            return lab_guac::reject(&mut tx, status, &message).await;
        }
    };

    let started_at = db::now();
    let recording_setup = match &target {
        ResolvedTarget::Machine(m) => {
            start_recording_row(&st, &user, m, &ticket, protocol, started_at).await
        }
        ResolvedTarget::BuildJob { .. } => None,
    };
    let recording_id = recording_setup.as_ref().map(|(id, _)| *id);
    let recording_target = recording_setup
        .as_ref()
        .map(|(_, path)| RecordingTarget::new(path, st.config.max_recording_bytes()));
    let recording_control = recording_target.as_ref().map(|_| RecordingControl::new());

    let cfg = RelayConfig {
        // Read-only viewers don't send keyboard/mouse input, so disable inactivity disconnect.
        inactivity_timeout: (!ticket.read_only && st.config.console_idle_timeout_secs > 0)
            .then(|| Duration::from_secs(st.config.console_idle_timeout_secs)),
        read_only: ticket.read_only,
        recording: recording_target,
        recording_control: recording_control.clone(),
        ..RelayConfig::default()
    };
    let tunnel_id = cfg.tunnel_id;
    let guacd_connection = session.connection_id.clone();

    let mut open_detail = serde_json::json!({
        "protocol": protocol,
        "tunnel_id": tunnel_id,
        "guacd_connection": guacd_connection,
        "read_only": ticket.read_only,
        "joined": joined,
    });
    if let Some(rec_id) = recording_id {
        open_detail["recording_id"] = rec_id.to_string().into();
    }
    match &target {
        ResolvedTarget::Machine(m) => {
            tracing::info!(
                machine = %m.name,
                user = %user.0.login,
                protocol = label(protocol),
                read_only = ticket.read_only,
                joined,
                ?recording_id,
                %tunnel_id,
                %guacd_connection,
                "console opened"
            );
            if let Err(e) = audit(&st, &user, "console.open", m, open_detail).await {
                tracing::warn!(error = %e, "console: audit failed");
            }
        }
        ResolvedTarget::BuildJob {
            job_id,
            label: build_label,
        } => {
            tracing::info!(
                job = %job_id,
                build_vm = %build_label,
                user = %user.0.login,
                protocol = label(protocol),
                read_only = ticket.read_only,
                joined,
                %tunnel_id,
                %guacd_connection,
                "build console opened"
            );
            open_detail["vm_name"] = build_label.clone().into();
            open_detail["node_id"] = ticket.node_id.clone().into();
            if let Err(e) = db::audit(
                &st.db,
                Some(&user.0),
                "image.build.console.open",
                "job",
                Some(job_id.to_string()),
                user.audit_detail(open_detail),
            )
            .await
            {
                tracing::warn!(error = %e, %job_id, "build console: audit failed");
            }
        }
    }

    // Track active session in memory so viewers see live badge, can join read-only,
    // and secret typing can atomically pause/blank its `.guac` recording.
    let active_guard = st.active_consoles.register_with_recording_control(
        LiveConsoleEntry {
            session_id: tunnel_id,
            machine_id: target.session_key(),
            user_login: user.0.login.clone(),
            guacd_connection_id: guacd_connection,
            protocol,
            read_only: ticket.read_only,
            recording_id,
            started_at,
        },
        recording_control,
    );
    // An open machine console keeps the machine from counting as idle; closing it counts as activity.
    let open = match &target {
        ResolvedTarget::Machine(m) => {
            let guard = st.lifecycle.console_opened(m.id);
            let _ = emit_machine(&st, m.id).await;
            crate::lifecycle::touch(&st, m.id).await;
            Some(guard)
        }
        ResolvedTarget::BuildJob { .. } => None,
    };

    let shutdown_token = st.shutdown.clone();
    let revoked_fut = user
        .session_id()
        .map(|sid| st.session_revocations.watch_revoked(user.0.id, sid));
    let stop = async move {
        if let Some(revoked) = revoked_fut {
            tokio::select! {
                () = shutdown_token.cancelled() => {}
                () = revoked => {}
            }
        } else {
            shutdown_token.cancelled().await;
        }
    };
    let stats = lab_guac::relay(session, rx, tx, &cfg, stop).await;

    drop(active_guard);
    drop(open);
    if let ResolvedTarget::Machine(m) = &target {
        let _ = emit_machine(&st, m.id).await;
        crate::lifecycle::touch(&st, m.id).await;
    }

    finalize_recording(&st, recording_setup, &stats).await;

    let secs = (stats.duration.as_secs_f64() * 1000.0).round() / 1000.0;
    let mut detail = serde_json::json!({
        "protocol": protocol,
        "tunnel_id": tunnel_id,
        "duration_secs": secs,
        "reason": stats.end.as_str(),
        "read_only": ticket.read_only,
        "joined": joined,
        "bytes_to_browser": stats.to_client_bytes,
        "bytes_to_guacd": stats.to_guacd_bytes,
    });
    if let (Some(rec_id), Some(outcome)) = (recording_id, &stats.recording) {
        detail["recording_id"] = rec_id.to_string().into();
        detail["recording_bytes"] = outcome.bytes_written.into();
        detail["recording_capped"] = outcome.capped.into();
    }
    if let lab_guac::EndReason::ClientProtocol(e)
    | lab_guac::EndReason::GuacdProtocol(e)
    | lab_guac::EndReason::ClientIo(e)
    | lab_guac::EndReason::GuacdIo(e) = &stats.end
    {
        detail["error"] = e.clone().into();
    }
    match &target {
        ResolvedTarget::Machine(m) => {
            tracing::info!(
                machine = %m.name,
                user = %user.0.login,
                %tunnel_id,
                read_only = ticket.read_only,
                end = stats.end.as_str(),
                duration_secs = secs,
                "console closed"
            );
            if let Err(e) = audit(&st, &user, "console.close", m, detail).await {
                tracing::warn!(error = %e, "console: audit failed");
            }
        }
        ResolvedTarget::BuildJob {
            job_id,
            label: build_label,
        } => {
            tracing::info!(
                job = %job_id,
                build_vm = %build_label,
                user = %user.0.login,
                %tunnel_id,
                read_only = ticket.read_only,
                end = stats.end.as_str(),
                duration_secs = secs,
                "build console closed"
            );
            detail["vm_name"] = build_label.clone().into();
            detail["node_id"] = ticket.node_id.clone().into();
            if let Err(e) = db::audit(
                &st.db,
                Some(&user.0),
                "image.build.console.close",
                "job",
                Some(job_id.to_string()),
                user.audit_detail(detail),
            )
            .await
            {
                tracing::warn!(error = %e, %job_id, "build console: audit failed");
            }
        }
    }
}
