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
        /// Take a snapshot called "clean" once the new machine is ready (default true).
        /// labd takes it as part of the create job, so it happens even if you close the tab.
        #[serde(default = "default_true")]
        #[ts(as = "Option<bool>", optional)]
        pub take_clean_snapshot: bool,
        /// Network to attach it to. Only `"lab"` (the private lab network) for now;
        /// omit for the default.
        #[serde(default)]
        #[ts(optional)]
        pub network: Option<String>,
        /// Delete automatically after this many days (1-365). Stored as the machine's
        /// `expires_at`; labd deletes it then (WP-22), after a warning a day before.
        #[serde(default)]
        #[ts(optional)]
        pub expires_in_days: Option<u32>,
        /// A base image made from a machine (WP-21, `Image::custom` set) to clone instead
        /// of the catalog image; it must be based on `os_variant`.
        #[serde(default)]
        #[ts(optional)]
        pub base_image_id: Option<Uuid>,
        /// Network condition (WP-15); omit for normal. It takes effect once the machine is
        /// set up (after the clean snapshot and an automatic agent install).
        #[serde(default)]
        #[ts(optional)]
        pub network_condition: Option<crate::NetworkCondition>,
    }

    /// `POST /api/machines/batch`: create several machines with the same choices.
    pub struct CreateMachinesRequest {
        /// What each machine gets. Its `name` is the base: the machines are called
        /// `<name>-1` to `<name>-<count>`.
        pub machine: CreateMachineRequest,
        /// How many (2-10). Quota and host RAM are checked for all of them up front.
        pub count: u32,
    }

    /// 202 response of `POST /api/machines/batch`: each machine with its create job, in
    /// order. The jobs queue; a few run at a time.
    pub struct CreateMachinesResponse {
        pub machines: Vec<CreateMachineResponse>,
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
        /// Share with the whole team: every member can open and use it. Owner/admin only.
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
        /// Ignored: everyone sees every machine (ADR-0002 #2). Kept so older clients work.
        #[serde(default)]
        pub all: bool,
    }

    /// `PATCH /api/host` (admins); omitted fields are unchanged.
    #[derive(Default)]
    pub struct UpdateHostRequest {
        /// RAM (MiB) always left free for non-lab services. Overrides labd's config.
        #[serde(default)]
        #[ts(optional)]
        pub memory_reserve_mib: Option<u64>,
    }

    /// `GET /api/host/lifecycle` (everyone) and the response of `PATCH` (admins): what
    /// labd does on its own with expired and idle machines (WP-22). Only machines labd
    /// created are ever touched.
    pub struct LifecycleSettings {
        /// Delete machines whose `expires_at` has passed (default on). Off: nothing is
        /// deleted, labd only logs what it would delete.
        pub expiry_enabled: bool,
        /// Stop running machines after this many hours without activity (no open console,
        /// no job, no API action on it). 0 = off. Default 4.
        pub idle_stop_hours: u32,
    }

    /// `PATCH /api/host/lifecycle` (admins); omitted fields are unchanged.
    #[derive(Default)]
    pub struct UpdateLifecycleRequest {
        #[serde(default)]
        #[ts(optional)]
        pub expiry_enabled: Option<bool>,
        /// 0 (off) to 720.
        #[serde(default)]
        #[ts(optional)]
        pub idle_stop_hours: Option<u32>,
    }

    /// `PUT /api/machines/{id}/expiry` (owner or admin).
    pub struct SetExpiryRequest {
        /// Delete it this many days from now (1-365); null = never.
        pub expires_in_days: Option<u32>,
    }

    /// `PUT /api/machines/{id}/keep-running` (owner or admin).
    pub struct KeepRunningRequest {
        /// true = never stop it for being idle.
        pub keep_running: bool,
    }

    /// An org setting (`GET`/`PUT /api/settings/{key}`), e.g. admin-written help text.
    pub struct Setting {
        /// One of the known keys: `agent_code_help`, `team_contact`.
        pub key: String,
        /// The text (Markdown). Empty until an admin sets it.
        pub value: String,
        /// None until an admin first saves it.
        #[ts(type = "string | null")]
        #[schema(value_type = Option<String>)]
        #[serde(with = "time::serde::rfc3339::option")]
        pub updated_at: Option<OffsetDateTime>,
        /// Login of the admin who last saved it.
        pub updated_by: Option<String>,
    }

    /// `PUT /api/settings/{key}` (admins).
    pub struct PutSettingRequest {
        pub value: String,
    }

    /// Query of `GET /api/jobs/{id}/log`.
    #[derive(Default, IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct JobLogQuery {
        /// Max lines (default 200, max 1000): the most recent ones, oldest first.
        #[serde(default)]
        #[ts(optional)]
        pub limit: Option<u32>,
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
    // A machine is the biggest event, and the most common one: boxing it buys nothing.
    #[allow(clippy::large_enum_variant)]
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
        /// This labd's instance id (stamped into every VM it defines). Absent from labds
        /// older than WP-17.
        #[serde(default)]
        pub instance_id: Option<String>,
    }
}

fn default_true() -> bool {
    true
}
