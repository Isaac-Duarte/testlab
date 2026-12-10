//! Browser consoles (ADR-0001): labd tunnels the Guacamole protocol between the browser
//! (guacamole-common-js over a WebSocket) and guacd, which speaks VNC/RDP/SSH to the machine.
//!
//! 1. `POST /api/machines/{id}/console` checks access (ADR-0002 #2: owner, people it's
//!    shared with, admins), picks an endpoint and returns a single-use 60 s token.
//! 2. `GET /api/console/ws?token=...` redeems it, upgrades to a WebSocket (subprotocol
//!    `guacamole`), connects to guacd and relays. Opening and closing are audit-logged.

use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use lab_core::{
    ApiError, ConsoleEndpoint, ConsoleProtocol, ConsoleRecording, LabError, LabResult, Machine,
    MachineState, OpenConsoleRequest, OpenConsoleResponse, OsFamily, StorageKind,
};
use lab_guac::{
    ClientFrame, ClientInfo, GuacError, RecordingTarget, RelayConfig, ServerFrame, Status,
};
use serde::Deserialize;
use std::time::Duration;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::api::recordings::recording_file_path;
use crate::auth::CurrentUser;
use crate::console::{LiveConsoleEntry, RedeemError, Ticket};
use crate::db;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppError};
use crate::services::machines::{audit, can_use, emit_machine, provider_for};
use crate::state::AppState;

pub const WS_PATH: &str = "/api/console/ws";
/// Connecting to guacd plus the whole handshake.
const GUACD_TIMEOUT: Duration = Duration::from_secs(15);
/// Minimum free space required on `data_dir` (on top of `Storage::MARGIN_BYTES`) before
/// starting a recorded console session.
const RECORDING_PREFLIGHT_BYTES: u64 = 64 * 1024 * 1024;

/// Who may open a machine's console: whoever may use it (owner, everyone when it's shared
/// with the team, admins). Same rule as start/stop, see [`can_use`].
pub fn can_open_console(user: &CurrentUser, m: &Machine) -> bool {
    can_use(user, m)
}

/// The error type of the console endpoint: an [`AppError`], or an "unsupported" with a
/// specific hint (`LabError::Unsupported` has no hint of its own).
#[derive(Debug)]
pub enum ConsoleError {
    App(AppError),
    Unsupported { message: String, hint: String },
}

impl From<LabError> for ConsoleError {
    fn from(e: LabError) -> Self {
        Self::App(e.into())
    }
}

impl From<AppError> for ConsoleError {
    fn from(e: AppError) -> Self {
        Self::App(e)
    }
}

impl IntoResponse for ConsoleError {
    fn into_response(self) -> Response {
        match self {
            Self::App(e) => e.into_response(),
            Self::Unsupported { message, hint } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(ApiError {
                    code: "unsupported".into(),
                    message,
                    hint: Some(hint),
                    field: None,
                }),
            )
                .into_response(),
        }
    }
}

fn label(p: ConsoleProtocol) -> &'static str {
    match p {
        ConsoleProtocol::Vnc => "VNC",
        ConsoleProtocol::Spice => "SPICE",
        ConsoleProtocol::Rdp => "RDP",
        ConsoleProtocol::Ssh => "SSH",
        ConsoleProtocol::Webrtc => "WebRTC",
    }
}

fn has_rdp_credentials(ep: &ConsoleEndpoint) -> bool {
    ep.username.as_deref().is_some_and(|u| !u.is_empty())
        && ep.password.as_deref().is_some_and(|p| !p.is_empty())
}

/// Pick the console to open.
///
/// Requested protocol: that one, if the machine has it. Otherwise:
/// - When `read_only` is true (watching live without joining an existing session), prefers
///   VNC first even on Windows so watching an AI/MCP run never kicks the active local console
///   session off into an RDP session.
/// - Otherwise Windows prefers RDP when the guest has an IP (an RDP endpoint exists) and RDP
///   credentials are configured, then VNC; everything else gets its graphical display (VNC,
///   then SPICE), with SSH as the last resort for headless Linux. SPICE can't go through
///   guacd 1.6, hence the hint.
pub fn pick_endpoint(
    m: &Machine,
    endpoints: &[ConsoleEndpoint],
    requested: Option<ConsoleProtocol>,
    read_only: bool,
) -> Result<ConsoleEndpoint, ConsoleError> {
    let find = |p: ConsoleProtocol| endpoints.iter().find(|e| e.protocol == p);
    let picked = if let Some(p) = requested {
        find(p).ok_or_else(|| {
            let available: Vec<_> = endpoints
                .iter()
                .filter(|e| lab_guac::supported(e.protocol))
                .map(|e| label(e.protocol))
                .collect();
            let hint = if available.is_empty() {
                "Wait until it has finished starting, then try again.".to_owned()
            } else {
                format!("Open it with {} instead.", available.join(" or "))
            };
            LabError::Conflict {
                message: format!("{} has no {} console right now", m.name, label(p)),
                hint: Some(hint),
            }
        })?
    } else if read_only {
        let rdp = endpoints
            .iter()
            .find(|e| e.protocol == ConsoleProtocol::Rdp && has_rdp_credentials(e));
        find(ConsoleProtocol::Vnc)
            .or_else(|| find(ConsoleProtocol::Spice))
            .or(rdp)
            .or_else(|| find(ConsoleProtocol::Ssh))
            .ok_or_else(|| {
                LabError::conflict(
                    format!("{} has no console that can be shown right now", m.name),
                    Some("Wait until it has finished starting, then try again."),
                )
            })?
    } else {
        let rdp = endpoints
            .iter()
            .find(|e| e.protocol == ConsoleProtocol::Rdp && has_rdp_credentials(e));
        let order: &[ConsoleProtocol] = match m.os {
            OsFamily::Linux => &[
                ConsoleProtocol::Vnc,
                ConsoleProtocol::Spice,
                ConsoleProtocol::Ssh,
            ],
            OsFamily::Windows | OsFamily::MacOs => &[ConsoleProtocol::Vnc, ConsoleProtocol::Spice],
        };
        let rdp = rdp.filter(|_| m.os == OsFamily::Windows);
        rdp.or_else(|| order.iter().find_map(|p| find(*p)))
            .ok_or_else(|| {
                LabError::conflict(
                    format!("{} has no console that can be shown right now", m.name),
                    Some("Wait until it has finished starting, then try again."),
                )
            })?
    };
    // Rejects what guacd can't show (SPICE, WebRTC), with a specific hint.
    if let Err(e @ GuacError::Unsupported { .. }) =
        lab_guac::connection_config_with_options(picked, read_only)
    {
        return Err(ConsoleError::Unsupported {
            message: e.to_string(),
            hint: e.hint().to_owned(),
        });
    }
    Ok(picked.clone())
}

/// Fill in the guest's account on RDP/SSH endpoints that don't carry credentials yet.
pub fn add_guest_credentials(endpoints: &mut [ConsoleEndpoint], username: &str, password: &str) {
    for ep in endpoints.iter_mut().filter(|e| {
        matches!(e.protocol, ConsoleProtocol::Rdp | ConsoleProtocol::Ssh) && e.username.is_none()
    }) {
        ep.username = Some(username.to_owned());
        ep.password = Some(password.to_owned());
    }
}

fn validate(req: &OpenConsoleRequest) -> LabResult<()> {
    if !(1..=8192).contains(&req.width) || !(1..=8192).contains(&req.height) {
        return Err(LabError::invalid(
            "The console size must be between 1 and 8192 pixels each way",
            Some("Send the browser window's size in device pixels."),
        ));
    }
    if !(48..=480).contains(&req.dpi) {
        return Err(LabError::invalid(
            "The console DPI must be between 48 and 480",
            Some("Send 96 for a normal screen (multiply by devicePixelRatio for HiDPI)."),
        ));
    }
    if let Some(tz) = &req.timezone
        && (tz.is_empty()
            || tz.len() > 64
            || !tz
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/_+-".contains(c)))
    {
        return Err(LabError::invalid(
            format!("\"{tz}\" isn't a time zone"),
            Some("Send an IANA zone such as Europe/Berlin, or leave it out."),
        ));
    }
    Ok(())
}

/// Get a single-use token (valid 60 s) to open a machine's console in the browser.
#[utoipa::path(post, path = "/api/machines/{id}/console", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = OpenConsoleRequest,
    responses(
        (status = 200, body = OpenConsoleResponse),
        (status = 403, body = lab_core::ApiError, description = "Not the owner, not shared with you, not an admin"),
        (status = 409, body = lab_core::ApiError, description = "Not running, or no such console right now"),
        (status = 422, body = lab_core::ApiError, description = "The console type can't be shown in the browser (e.g. SPICE)"),
    ))]
pub async fn open_console(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<OpenConsoleRequest>,
) -> Result<ApiJson<OpenConsoleResponse>, ConsoleError> {
    user.require_human_session()?;
    validate(&req)?;
    let m = db::get_machine(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That machine"))?;
    if !can_open_console(&user, &m) {
        return Err(LabError::forbidden(
            format!(
                "Only {} (the owner) or an admin can open this machine's console; it isn't shared",
                m.owner_login
            ),
            Some(&format!(
                "Ask {} to share it, or create your own machine.",
                m.owner_login
            )),
        )
        .into());
    }
    if m.state != MachineState::Running {
        return Err(LabError::conflict(
            format!("{} isn't running", m.name),
            Some("Start it first."),
        )
        .into());
    }
    if req.record {
        let need = RECORDING_PREFLIGHT_BYTES.min(st.config.max_recording_bytes());
        st.storage.require_space_as(
            StorageKind::Data,
            need,
            "recording this console session",
            user.is_admin(),
        )?;
    }

    let provider = provider_for(&st, &m.provider)?;
    let mut endpoints = provider.consoles(&m.backend_ref).await?;
    // When offline or isolated, the host can't reach the guest's own RDP/SSH: only the
    // screen console (a host-side display) works.
    if matches!(
        m.network_condition.mode,
        lab_core::NetworkMode::Offline | lab_core::NetworkMode::Isolated
    ) {
        endpoints.retain(|e| e.scope != lab_core::ConsoleScope::GuestNetwork);
    }
    // RDP/SSH into the guest use the local account Testlab created in it (never logged).
    if let Some(g) = crate::images::store::get_guest(&st.db, &st.secrets, m.id).await? {
        add_guest_credentials(&mut endpoints, &g.username, &g.password);
    }

    let join_target = if req.read_only {
        st.active_consoles.joinable_connection(m.id, req.protocol)
    } else {
        None
    };
    let endpoint = pick_endpoint(&m, &endpoints, req.protocol, req.read_only)?;
    let (join_connection_id, protocol, joined) = match join_target {
        Some((conn_id, active_proto)) => (Some(conn_id), active_proto, true),
        None => (None, endpoint.protocol, false),
    };
    let recording_id = req.record.then(Uuid::new_v4);

    let token = st.consoles.issue(Ticket {
        user_id: user.0.id,
        machine_id: m.id,
        endpoint,
        client: ClientInfo {
            width: req.width,
            height: req.height,
            dpi: req.dpi,
            timezone: req.timezone,
            name: Some(user.0.login.clone()),
            ..ClientInfo::default()
        },
        read_only: req.read_only,
        join_connection_id,
        record: req.record,
        recording_id,
    });
    Ok(ApiJson(OpenConsoleResponse {
        token,
        protocol,
        ws_url: WS_PATH.into(),
        expires_in_secs: st.consoles.ttl().as_secs() as u32,
        read_only: req.read_only,
        recording: req.record,
        recording_id,
        joined,
    }))
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ConsoleWsQuery {
    /// From `POST /api/machines/{id}/console`.
    pub token: String,
}

/// The console tunnel: a WebSocket (subprotocol `guacamole`) carrying the Guacamole
/// protocol, for guacamole-common-js's `WebSocketTunnel`. Problems after the upgrade
/// (expired token, guacd down) arrive as a Guacamole `error` instruction plus a close
/// frame whose reason is the Guacamole status code.
#[utoipa::path(get, path = "/api/console/ws", tag = "machines", params(ConsoleWsQuery),
    responses(
        (status = 101, description = "Switching to the Guacamole WebSocket tunnel"),
        (status = 400, body = lab_core::ApiError, description = "Not a WebSocket request, or no token"),
    ))]
pub async fn console_ws(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiQuery(q): ApiQuery<ConsoleWsQuery>,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, AppError> {
    user.require_human_session()?;
    let Ok(ws_permit) = st.ws_concurrency.clone().try_acquire_owned() else {
        return Ok(crate::hardening::service_unavailable_json(
            "Too many active console sessions",
            "Close an existing console tab and try again.",
        ));
    };
    let ws = ws.map_err(|r| {
        LabError::invalid(
            format!("This endpoint needs a WebSocket: {}", r.body_text()),
            Some("Connect with guacamole-common-js's WebSocketTunnel."),
        )
    })?;
    // Redeem now, so the token is spent even if the upgrade never completes.
    let ticket = st.consoles.redeem(&q.token);
    Ok(ws
        .protocols([lab_guac::SUBPROTOCOL])
        .on_upgrade(move |socket| async move {
            let _ws_permit = ws_permit;
            run_tunnel(st, user, ticket, socket).await;
        }))
}

async fn run_tunnel(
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
    // Re-check: the machine may have gone, or been unshared, since the token was issued.
    let m = match db::get_machine(&st.db, ticket.machine_id).await {
        Ok(Some(m)) if can_open_console(&user, &m) => m,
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
    };

    let mut protocol = ticket.endpoint.protocol;
    let mut joined = false;
    let session = if let Some(ref conn_id) = ticket.join_connection_id {
        let join_cfg = lab_guac::join_config(conn_id, ticket.read_only);
        match lab_guac::connect(
            &st.config.guacd_addr,
            &join_cfg,
            &ticket.client,
            GUACD_TIMEOUT,
        )
        .await
        {
            Ok(s) => {
                joined = true;
                Ok(s)
            }
            Err(GuacError::Closed(_) | GuacError::Upstream { .. }) => {
                // Primary session ended between ticket issue and WS upgrade: fall back to a fresh
                // read-only connection so watching still succeeds cleanly.
                tracing::debug!(
                    machine = %m.name,
                    conn_id,
                    "console: join target closed; opening fresh read-only connection"
                );
                match lab_guac::connection_config_with_options(&ticket.endpoint, ticket.read_only) {
                    Ok(cfg) => {
                        lab_guac::connect(
                            &st.config.guacd_addr,
                            &cfg,
                            &ticket.client,
                            GUACD_TIMEOUT,
                        )
                        .await
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    } else {
        match lab_guac::connection_config_with_options(&ticket.endpoint, ticket.read_only) {
            Ok(cfg) => {
                lab_guac::connect(&st.config.guacd_addr, &cfg, &ticket.client, GUACD_TIMEOUT).await
            }
            Err(e) => Err(e),
        }
    };
    let session = match session {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(machine = %m.name, protocol = label(protocol), error = %e, "console: guacd handshake failed");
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
    if joined && let Some((_, active_proto)) = st.active_consoles.joinable_connection(m.id, None) {
        protocol = active_proto;
    }

    let started_at = db::now();
    let recording_setup = if ticket.record {
        let rec_id = ticket.recording_id.unwrap_or_else(Uuid::new_v4);
        let rec_path = recording_file_path(&st, rec_id);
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
                tracing::warn!(machine = %m.name, error = %e, "console: failed to insert recording row; continuing unrecorded");
                None
            }
        }
    } else {
        None
    };

    let recording_id = recording_setup.as_ref().map(|(id, _)| *id);
    let recording_target = recording_setup
        .as_ref()
        .map(|(_, path)| RecordingTarget::new(path, st.config.max_recording_bytes()));

    let cfg = RelayConfig {
        // Read-only viewers don't send keyboard/mouse input, so disable inactivity disconnect.
        inactivity_timeout: (!ticket.read_only && st.config.console_idle_timeout_secs > 0)
            .then(|| Duration::from_secs(st.config.console_idle_timeout_secs)),
        read_only: ticket.read_only,
        recording: recording_target,
        ..RelayConfig::default()
    };
    let tunnel_id = cfg.tunnel_id;
    let guacd_connection = session.connection_id.clone();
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
    if let Err(e) = audit(&st, &user, "console.open", &m, open_detail).await {
        tracing::warn!(error = %e, "console: audit failed");
    }

    // Track active session in memory so viewers see live badge & can join read-only.
    let active_guard = st.active_consoles.register(LiveConsoleEntry {
        session_id: tunnel_id,
        machine_id: m.id,
        user_login: user.0.login.clone(),
        guacd_connection_id: guacd_connection,
        protocol,
        read_only: ticket.read_only,
        recording_id,
        started_at,
    });
    // An open console keeps the machine from counting as idle; closing it counts as activity.
    let open = st.lifecycle.console_opened(m.id);
    let _ = emit_machine(&st, m.id).await;
    crate::lifecycle::touch(&st, m.id).await;

    let stats = lab_guac::relay(session, rx, tx, &cfg, st.shutdown.clone().cancelled_owned()).await;

    drop(active_guard);
    drop(open);
    let _ = emit_machine(&st, m.id).await;
    crate::lifecycle::touch(&st, m.id).await;

    // Finalize recording row (or clean up empty file if session ended before any frame arrived).
    if let Some((rec_id, rec_path)) = recording_setup {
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
                    tracing::warn!(error = %e, recording_id = %rec_id, "console: failed to finalize recording row");
                }
            }
            _ => {
                let _ = tokio::fs::remove_file(&rec_path).await;
                let _ = db::delete_recording(&st.db, rec_id).await;
            }
        }
    }

    let secs = (stats.duration.as_secs_f64() * 1000.0).round() / 1000.0;
    tracing::info!(
        machine = %m.name,
        user = %user.0.login,
        %tunnel_id,
        read_only = ticket.read_only,
        end = stats.end.as_str(),
        duration_secs = secs,
        "console closed"
    );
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
    if let Err(e) = audit(&st, &user, "console.close", &m, detail).await {
        tracing::warn!(error = %e, "console: audit failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::{ConsoleScope, ProviderKind, Resources};

    fn machine(os: OsFamily) -> Machine {
        Machine {
            id: Uuid::new_v4(),
            name: "m".into(),
            owner_id: Uuid::new_v4(),
            owner_login: "alice@example.com".into(),
            os,
            os_variant: "x".into(),
            provider: ProviderKind::Libvirt,
            backend_ref: "tl-x".into(),
            state: MachineState::Running,
            resources: Resources {
                vcpus: 1,
                memory_mib: 1024,
                disk_gib: 8,
            },
            agent_profile_id: None,
            agent_installed: false,
            agent_state: lab_core::AgentState::NotInstalled,
            agent_version: None,
            ip_address: None,
            notes: String::new(),
            shared: false,
            imported: false,
            created_at: db::now(),
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: db::now(),
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::default(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
        }
    }

    fn ep(protocol: ConsoleProtocol, creds: bool) -> ConsoleEndpoint {
        ConsoleEndpoint {
            protocol,
            scope: match protocol {
                ConsoleProtocol::Rdp | ConsoleProtocol::Ssh => ConsoleScope::GuestNetwork,
                _ => ConsoleScope::HostLoopback,
            },
            host: "127.0.0.1".into(),
            port: 1,
            username: creds.then(|| "lab".into()),
            password: creds.then(|| "pw".into()),
        }
    }

    fn pick(
        os: OsFamily,
        eps: &[ConsoleEndpoint],
        req: Option<ConsoleProtocol>,
    ) -> ConsoleProtocol {
        match pick_endpoint(&machine(os), eps, req, false) {
            Ok(e) => e.protocol,
            Err(e) => panic!("{e:?}"),
        }
    }

    use ConsoleProtocol::*;

    #[test]
    fn windows_prefers_rdp_only_with_credentials() {
        let w = OsFamily::Windows;
        assert_eq!(pick(w, &[ep(Vnc, false), ep(Rdp, true)], None), Rdp);
        assert_eq!(pick(w, &[ep(Vnc, false), ep(Rdp, false)], None), Vnc);
        assert_eq!(pick(w, &[ep(Vnc, false)], None), Vnc);
        // Asked for explicitly: allowed even without stored credentials.
        assert_eq!(pick(w, &[ep(Vnc, false), ep(Rdp, false)], Some(Rdp)), Rdp);
        // Read-only watch prefers VNC over RDP even on Windows so watching AI/MCP runs doesn't
        // hijack the active desktop session.
        assert_eq!(
            pick_endpoint(&machine(w), &[ep(Vnc, false), ep(Rdp, true)], None, true)
                .unwrap()
                .protocol,
            Vnc
        );
    }

    #[test]
    fn linux_and_macos_get_the_display() {
        let l = OsFamily::Linux;
        assert_eq!(pick(l, &[ep(Ssh, false), ep(Vnc, false)], None), Vnc);
        assert_eq!(pick(l, &[ep(Ssh, false), ep(Vnc, false)], Some(Ssh)), Ssh);
        assert_eq!(pick(l, &[ep(Ssh, false)], None), Ssh, "headless server");
        assert_eq!(
            pick(OsFamily::MacOs, &[ep(Spice, false), ep(Vnc, false)], None),
            Vnc
        );
        // RDP credentials don't matter for non-Windows machines.
        assert_eq!(pick(l, &[ep(Rdp, true), ep(Vnc, false)], None), Vnc);
    }

    #[test]
    fn spice_only_is_unsupported_with_hint() {
        match pick_endpoint(&machine(OsFamily::Linux), &[ep(Spice, false)], None, false) {
            Err(ConsoleError::Unsupported { hint, message }) => {
                assert_eq!(hint, lab_guac::SPICE_HINT);
                assert!(message.contains("SPICE"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn missing_console_is_a_conflict_with_alternatives() {
        match pick_endpoint(
            &machine(OsFamily::Linux),
            &[ep(Vnc, false)],
            Some(Ssh),
            false,
        ) {
            Err(ConsoleError::App(AppError(LabError::Conflict { hint, .. }))) => {
                assert_eq!(hint.as_deref(), Some("Open it with VNC instead."));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            pick_endpoint(&machine(OsFamily::Linux), &[], None, false),
            Err(ConsoleError::App(AppError(LabError::Conflict { .. })))
        ));
    }
}
