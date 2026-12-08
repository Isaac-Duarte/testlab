//! HTTP API request/response bodies, query strings, the SSE event and the audit entry.
//! labd serves these; the web UI gets them as TypeScript via ts-rs.

use time::OffsetDateTime;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::{ConsoleProtocol, Job, Machine, OsFamily, Quota, Resources, Role, SizePreset};

api_type! {
    /// `POST /api/machines`
    pub struct CreateMachineRequest {
        /// Letters, digits, `.`, `_`, `-` (max 48); unique among your machines.
        pub name: String,
        pub os: OsFamily,
        /// Catalog id, e.g. "win11-24h2", "ubuntu-24.04-desktop".
        pub os_variant: String,
        pub size: SizePreset,
        /// Required when `size` is `custom`; overrides the preset otherwise.
        #[serde(default)]
        #[ts(optional)]
        pub resources: Option<Resources>,
        #[serde(default)]
        pub gpu: bool,
        #[serde(default)]
        #[ts(optional)]
        pub agent_profile_id: Option<Uuid>,
    }

    /// 202 response of `POST /api/machines`.
    pub struct CreateMachineResponse {
        pub machine: Machine,
        /// The `create_machine` job; follow it via `/api/events` or `/api/jobs/{id}`.
        pub job: Job,
    }

    /// `POST /api/machines/{id}/stop` (body optional).
    #[derive(Default)]
    pub struct StopRequest {
        /// Power off instead of asking the guest OS to shut down.
        #[serde(default)]
        pub force: bool,
    }

    /// `DELETE /api/machines/{id}`
    pub struct DeleteMachineRequest {
        /// Must equal the machine's name exactly.
        pub confirm_name: String,
    }

    /// `PATCH /api/machines/{id}`; omitted fields are unchanged.
    #[derive(Default)]
    pub struct UpdateMachineRequest {
        #[serde(default)]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default)]
        #[ts(optional)]
        pub notes: Option<String>,
        /// Let every teammate see this machine (read-only).
        #[serde(default)]
        #[ts(optional)]
        pub shared: Option<bool>,
    }

    /// `POST /api/machines/{id}/snapshots`
    pub struct CreateSnapshotRequest {
        /// Letters, digits, `.`, `_`, `-` (max 64), e.g. "before-agent-install".
        pub name: String,
        #[serde(default)]
        pub description: String,
    }

    /// `POST /api/machines/{id}/console`: ask for a browser console.
    pub struct OpenConsoleRequest {
        /// Which console to open; omit to get the best one for this machine (Windows: RDP
        /// when the guest has an IP and RDP credentials, otherwise VNC; everything else:
        /// the graphical display).
        #[serde(default)]
        #[ts(optional)]
        pub protocol: Option<ConsoleProtocol>,
        /// Display width in device pixels (1-8192).
        pub width: u32,
        /// Display height in device pixels (1-8192).
        pub height: u32,
        /// Display resolution, 96 for a normal screen (48-480).
        pub dpi: u32,
        /// The browser's IANA time zone, e.g. "Europe/Berlin" (used by RDP).
        #[serde(default)]
        #[ts(optional)]
        pub timezone: Option<String>,
    }

    /// Response of `POST /api/machines/{id}/console`.
    ///
    /// With guacamole-common-js: `new Guacamole.Client(new Guacamole.WebSocketTunnel(ws_url))`
    /// then `client.connect("token=" + encodeURIComponent(token))`.
    pub struct OpenConsoleResponse {
        /// Single-use; only works for you, for this machine, within `expires_in_secs`.
        pub token: String,
        /// The console that was picked.
        pub protocol: ConsoleProtocol,
        /// WebSocket path (relative to the portal's origin), without the token.
        pub ws_url: String,
        pub expires_in_secs: u32,
    }

    /// `PATCH /api/users/{id}` (admins); omitted fields are unchanged.
    #[derive(Default)]
    pub struct UpdateUserRequest {
        #[serde(default)]
        #[ts(optional)]
        pub role: Option<Role>,
        #[serde(default)]
        #[ts(optional)]
        pub quota: Option<Quota>,
    }

    /// Query of `GET /api/machines`.
    #[derive(Default, IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct ListMachinesQuery {
        /// Admins only: every machine, not just yours and shared ones.
        #[serde(default)]
        pub all: bool,
    }

    /// Query of `GET /api/jobs`.
    #[derive(Default, IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct JobsQuery {
        /// Only jobs for this machine.
        #[serde(default)]
        #[ts(optional)]
        pub machine_id: Option<Uuid>,
        /// Max results (default 50, max 500). Newest first.
        #[serde(default)]
        #[ts(optional)]
        pub limit: Option<u32>,
    }

    /// Query of `GET /api/audit`.
    #[derive(Default, IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct AuditQuery {
        /// Only entries about this target (machine/job/user id).
        #[serde(default)]
        #[ts(optional)]
        pub target_id: Option<String>,
        /// Max results (default 100, max 1000). Newest first.
        #[serde(default)]
        #[ts(optional)]
        pub limit: Option<u32>,
    }

    /// One row of the audit log (`GET /api/audit`).
    pub struct AuditEntry {
        pub id: i64,
        #[ts(type = "string")]
        #[schema(value_type = String)]
        #[serde(with = "time::serde::rfc3339")]
        pub at: OffsetDateTime,
        /// None for system actions (e.g. the reconciler importing a VM).
        pub user_id: Option<Uuid>,
        pub user_login: String,
        /// e.g. `machine.create`, `machine.stop`, `snapshot.revert`, `user.update`
        pub action: String,
        /// `machine`, `job` or `user`
        pub target_kind: String,
        pub target_id: Option<String>,
        /// Action-specific details (JSON object).
        #[ts(type = "Record<string, unknown>")]
        #[schema(value_type = Object)]
        pub detail: serde_json::Value,
    }

    /// One Server-Sent Event on `GET /api/events`: `{"type": "job", "data": {...}}`.
    #[serde(tag = "type", content = "data", rename_all = "snake_case")]
    pub enum Event {
        /// A job was created or changed (state, message, progress).
        Job(Job),
        /// A machine was created or its state/IP/metadata changed.
        Machine(Machine),
        /// A machine was removed.
        MachineDeleted { id: Uuid },
        /// This client missed events: refetch everything.
        Resync,
    }

    /// `GET /api/health`
    pub struct Health {
        pub status: String,
        pub version: String,
    }
}
