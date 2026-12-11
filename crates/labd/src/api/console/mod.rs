//! Browser consoles (ADR-0001): labd tunnels the Guacamole protocol between the browser
//! (guacamole-common-js over a WebSocket) and guacd, which speaks VNC/RDP/SSH to the machine.
//!
//! 1. `POST /api/machines/{id}/console` checks access (ADR-0002 #2: owner, people it's
//!    shared with, admins), picks an endpoint and returns a single-use 60 s token.
//! 2. `GET /api/console/ws?token=...` redeems it, upgrades to a WebSocket (subprotocol
//!    `guacamole`), connects to guacd and relays. Opening and closing are audit-logged.

mod endpoint;
mod tunnel;

pub use endpoint::{add_guest_credentials, pick_endpoint};

use axum::extract::State;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use lab_core::{
    ApiError, LabError, Machine, MachineState, OpenConsoleRequest, OpenConsoleResponse, StorageKind,
};
use lab_guac::ClientInfo;
use serde::Deserialize;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::console::Ticket;
use crate::db;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppError};
use crate::services::machines::{can_use, node_for_machine};
use crate::state::AppState;

pub const WS_PATH: &str = "/api/console/ws";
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
    endpoint::validate(&req)?;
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
    if m.state == MachineState::Hibernated {
        return Err(LabError::conflict(
            format!("{} is hibernated", m.name),
            Some("Resume it first, then open or watch its console."),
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

    let node = node_for_machine(&st, &m).await?;
    let provider = node.provider();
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
    let picked = pick_endpoint(&m, &endpoints, req.protocol, req.read_only)?;
    let (protocol, joined) = match &join_target {
        Some((_, active_proto)) => (*active_proto, true),
        None => (picked.protocol, false),
    };
    let recording_id = req.record.then(Uuid::new_v4);

    let token = st.consoles.issue(Ticket {
        user_id: user.0.id,
        machine_id: m.id,
        node_id: node.id.clone(),
        backend_ref: m.backend_ref.clone(),
        endpoint: picked,
        client: ClientInfo {
            width: req.width,
            height: req.height,
            dpi: req.dpi,
            timezone: req.timezone,
            name: Some(user.0.login.clone()),
            ..ClientInfo::default()
        },
        read_only: req.read_only,
        join_target,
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
            tunnel::run_tunnel(st, user, ticket, socket).await;
        }))
}
