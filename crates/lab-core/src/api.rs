//! HTTP API request and response payloads, query parameters, SSE [`Event`] frames, and
//! [`AuditEntry`] records.
//!
//! `labd` serves these shapes over JSON and OpenAPI; `ts-rs` exports the matching TypeScript
//! types to `web/src/lib/api/types/`.

use time::OffsetDateTime;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::{
    ConsoleProtocol, Job, KeyAction, LabError, LabResult, Machine, OsFamily, Quota, Resources,
    Role, SizePreset, UnicodeMode,
};

pub use crate::cua::{
    CropRegion, DisplayGeometry, FocusWindowRequest, GuestActRequest, GuestActResponse,
    GuestActStep, GuestTypeSecretRequest, GuestWaitCondition, GuestWaitForRequest,
    GuestWaitForResponse, HitlApproval, HitlMachineState, HitlRequest, HitlResumeRequest,
    HitlStatus, McpProfile, ScreenshotFormat, ScreenshotMeta, ScreenshotQuery, SettleOptions,
    SettleReport, StartHeadlessRecordingRequest, StartHeadlessRecordingResponse,
    StopHeadlessRecordingResponse, TrajectoryEvent, UiElement, UiTreeFormat, UiTreeRequest,
    UiTreeResponse, UiWindow,
};

api_type! {
    /// `POST /api/machines`
    pub struct CreateMachineRequest {
        /// Letters, digits, `.`, `_`, `-` (max 48); unique among your machines.
        pub name: String,
        pub os: OsFamily,
        /// Catalog id, e.g. "win11-24h2", "ubuntu-24.04-desktop".
        /// Optional when `iso_image_id` or `base_image_id` is provided.
        #[serde(default)]
        #[ts(as = "Option<String>", optional)]
        pub os_variant: String,
        pub size: SizePreset,
        /// Required when `size` is `custom`; overrides the preset otherwise.
        #[serde(default)]
        #[ts(optional)]
        pub resources: Option<Resources>,
        /// Ordered software packs to install automatically after setup and the `clean` snapshot.
        #[serde(default)]
        #[ts(as = "Option<Vec<crate::MachinePackInstallSpec>>", optional)]
        pub packs: Vec<crate::MachinePackInstallSpec>,
        /// Take a snapshot called "clean" once the new machine is ready (default true).
        /// labd takes it as part of the create job, so it happens even if you close the tab.
        #[serde(default = "crate::default_true")]
        #[ts(as = "Option<bool>", optional)]
        pub take_clean_snapshot: bool,
        /// Network to attach it to (e.g. `"lab"` for the private lab network); omit for
        /// the default network.
        #[serde(default)]
        #[ts(optional)]
        pub network: Option<String>,
        /// Delete automatically after this many days (1-365). Stored as the machine's
        /// `expires_at`; labd deletes it after a warning a day ahead.
        #[serde(default)]
        #[ts(optional)]
        pub expires_in_days: Option<u32>,
        /// A custom base image ([`crate::Image::custom`] set) to clone instead of the
        /// catalog image; it must be based on `os_variant`.
        #[serde(default)]
        #[ts(optional)]
        pub base_image_id: Option<Uuid>,
        /// Network condition; omit for normal. Applied once initial machine setup
        /// (clean snapshot and automatic software pack installs) completes.
        #[serde(default)]
        #[ts(optional)]
        pub network_condition: Option<crate::NetworkCondition>,
        /// Optional initial virtual thermal sensor configuration (KVM Linux and Windows VMs).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub thermal: Option<crate::SetThermalRequest>,
        /// Optional initial virtual ACPI battery configuration (KVM Linux and Windows VMs).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub battery: Option<crate::SetBatteryRequest>,
        /// Attach an available physical USB Wi-Fi adapter from the KVM compute node on creation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub wifi: Option<bool>,
        /// Optional target compute node id to pin placement to (omit for automatic scheduling).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub node_id: Option<String>,
        /// Boot a blank disk from this ready ISO image (`kind == "iso"`, custom or catalog)
        /// for interactive console installation. Mutually exclusive with `base_image_id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub iso_image_id: Option<Uuid>,
        /// Primary system disk controller bus (`virtio` or `sata`). Omit for OS/mode default
        /// (`sata` for Windows ISO boot, `virtio` otherwise).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub disk_bus: Option<crate::DiskBus>,
        /// UEFI Secure Boot override (`None` = OS default: `true` for Windows, `false` for Linux).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub secure_boot: Option<bool>,
        /// Emulated TPM 2.0 override (`None` = OS default: `true` for Windows, `false` for Linux).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub tpm: Option<bool>,
        /// When `iso_image_id` is set, also attach the `virtio-win` driver ISO (if ready in the
        /// library) as a second optical drive (`None` = auto-attach for Windows when ready,
        /// `false` for Linux).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub attach_virtio_win: Option<bool>,
        /// Required compute node placement labels that the scheduled node must match.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub node_labels: Vec<String>,
        /// Optional lowercase tags attached to the new machine (max 16).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub tags: Vec<String>,
        /// Optional project/team group to associate with this machine (required when `visibility == group`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub group_id: Option<Uuid>,
        /// Initial visibility scope (`private` by default, `group`, or `everyone`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub visibility: Option<crate::MachineVisibility>,
    }

    /// `POST /api/machines/{id}/media`: insert or swap a ready ISO image into a machine's
    /// virtual optical drive (running or stopped).
    #[serde(deny_unknown_fields)]
    pub struct AttachMediaRequest {
        /// Ready ISO image ID from `GET /api/images` (`kind == "iso"`).
        pub image_id: Uuid,
        /// Optional optical drive target device (e.g. `"sda"`, `"sdb"`). Omit for the primary slot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub target_dev: Option<String>,
    }

    /// `POST /api/machines/{id}/media/eject`: eject an ISO from a machine's virtual optical drive
    /// (body optional).
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct EjectMediaRequest {
        /// Optional optical drive target device (e.g. `"sda"`, `"sdb"`). Omit to eject the first
        /// occupied optical drive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub target_dev: Option<String>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub notes: Option<String>,
        /// Backwards-compatible alias for visibility (`true` maps to `everyone` when `visibility` is omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shared: Option<bool>,
        /// Updated visibility scope (`private`, `group`, or `everyone`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub visibility: Option<crate::MachineVisibility>,
        /// Assign this machine to a group (required when setting `visibility = group`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub group_id: Option<Uuid>,
        /// When `true`, clear the machine's group assignment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub clear_group: Option<bool>,
        /// Replace the machine's tag list (max 16 normalized lowercase tags).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub tags: Option<Vec<String>>,
        /// Replace direct per-user collaborator shares on this machine.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub shares: Option<Vec<crate::MachineShareInput>>,
    }

    /// `POST /api/machines/{id}/transfer` (admin human session only): transfer machine ownership.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct TransferMachineRequest {
        /// New owner's user ID.
        pub owner_id: Uuid,
        /// Optional new group assignment for the machine.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub group_id: Option<Uuid>,
        /// When `true`, clear the machine's group assignment during transfer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub clear_group: Option<bool>,
        /// When `true`, bypass the target owner's quota check (admin override).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub override_quota: Option<bool>,
    }

    /// `POST /api/machines/{id}/resize`; omitted fields keep the machine's current value.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct ResizeMachineRequest {
        /// New virtual CPU count (1-64).
        #[serde(default)]
        #[ts(optional)]
        pub vcpus: Option<u32>,
        /// New memory allocation in MiB (512-262144).
        #[serde(default)]
        #[ts(optional)]
        pub memory_mib: Option<u64>,
        /// New virtual disk size in GiB (grow-only; shrinking is refused).
        #[serde(default)]
        #[ts(optional)]
        pub disk_gib: Option<u64>,
        /// If the machine is running, stop it first, apply the new size, and start it again.
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub restart: bool,
    }

    /// `POST /api/machines/{id}/clone`: fork a machine (or one of its snapshots) into a new
    /// independent machine.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct CloneMachineRequest {
        /// Letters, digits, `.`, `_`, `-` (max 48); unique among your machines.
        pub name: String,
        /// Optional snapshot name on the source machine to fork from; omit to fork current state.
        #[serde(default)]
        #[ts(optional)]
        pub snapshot: Option<String>,
        /// Start the forked machine once disk cloning finishes (default `false`: starts stopped).
        #[serde(default)]
        #[ts(optional)]
        pub start: Option<bool>,
        /// Optional notes for the forked machine (max 4000 chars).
        #[serde(default)]
        #[ts(optional)]
        pub notes: Option<String>,
        /// Optional RFC 3339 automatic deletion timestamp (1..=365 days in the future).
        #[ts(type = "string | null", optional)]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub expires_at: Option<OffsetDateTime>,
        /// When `true`, allow cloning a hibernated machine's quiescent disk without resuming it first
        /// (saved RAM state is not copied because clones require a fresh MAC/UUID; starting the clone cold-boots).
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub warm_checkpoint: bool,
        /// Alias for `snapshot` used by checkpoint-oriented CUA callers (`snapshot` takes precedence if both are set).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub from_snapshot: Option<String>,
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
        /// the graphical display). When `read_only` is true with no active session to join,
        /// defaults to VNC first so watching an automated/MCP session does not disrupt it.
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
        /// Open in read-only watch mode (joins an active console session if one exists, or
        /// opens a fresh read-only connection so you can watch without sending input).
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub read_only: bool,
        /// Record this console session's Guacamole display stream to a `.guac` file on disk.
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub record: bool,
    }
}

api_type_no_debug! {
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
        /// Whether this console session is read-only.
        #[serde(default)]
        pub read_only: bool,
        /// Whether this console session is being recorded.
        #[serde(default)]
        pub recording: bool,
        /// Recording id if `recording` is true.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub recording_id: Option<Uuid>,
        /// `true` if this read-only session is joining an already-active console session.
        #[serde(default)]
        pub joined: bool,
    }
}

impl std::fmt::Debug for OpenConsoleResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenConsoleResponse")
            .field("token", &"[REDACTED]")
            .field("protocol", &self.protocol)
            .field("ws_url", &self.ws_url)
            .field("expires_in_secs", &self.expires_in_secs)
            .field("read_only", &self.read_only)
            .field("recording", &self.recording)
            .field("recording_id", &self.recording_id)
            .field("joined", &self.joined)
            .finish()
    }
}

api_type! {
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

    /// `GET /api/team/settings` (everyone) and the response of `PATCH` (admins).
    pub struct TeamSettings {
        /// The quota a person gets on their first visit. Changing it doesn't change anyone
        /// who already has one (edit them on the Team page).
        pub default_quota: Quota,
        /// Audit entries older than this many days are deleted (30 to 3650; default 365).
        pub audit_retention_days: u32,
    }

    /// `PATCH /api/team/settings` (admins); omitted fields are unchanged.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct UpdateTeamSettingsRequest {
        #[serde(default)]
        #[ts(optional)]
        pub default_quota: Option<Quota>,
        #[serde(default)]
        #[ts(optional)]
        pub audit_retention_days: Option<u32>,
    }

    /// The signed-in person's tour state.
    #[derive(Eq)]
    pub struct TourState {
        /// Finished or skipped it: don't show it on its own again.
        pub seen: bool,
        /// When (RFC 3339), if seen.
        pub seen_at: Option<String>,
    }

    /// Body of `PUT /api/me/tour`.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct SetTourRequest {
        /// `true` after finishing or skipping it; `false` to see it again on the next page load.
        pub seen: bool,
    }

    /// Query of `GET /api/machines`.
    #[derive(Default, IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct ListMachinesQuery {
        /// Ignored: visibility rules determine which machines are returned. Accepted for backwards compatibility.
        #[serde(default)]
        pub all: bool,
        /// Optional compute node id filter (`GET /api/machines?node_id=...`).
        #[serde(default)]
        #[ts(optional)]
        pub node_id: Option<String>,
        /// Optional group id filter (`GET /api/machines?group_id=...`).
        #[serde(default)]
        #[ts(optional)]
        pub group_id: Option<Uuid>,
        /// Optional machine tag filter (`GET /api/machines?tag=...`).
        #[serde(default)]
        #[ts(optional)]
        pub tag: Option<String>,
    }

    /// `PATCH /api/host` (admins); omitted fields are unchanged.
    #[derive(Default)]
    pub struct UpdateHostRequest {
        /// RAM (MiB) always left free for non-lab services. Overrides labd's config.
        #[serde(default)]
        #[ts(optional)]
        pub memory_reserve_mib: Option<u64>,
    }

    /// Action labd takes when a running machine is idle for `idle_stop_hours`.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum IdleAction {
        /// Shut the machine down (graceful shutdown, then power off on timeout).
        Stop,
        /// Save the machine's memory state to disk so it resumes where it left off.
        #[default]
        Hibernate,
    }

    /// `GET /api/host/lifecycle` (everyone) and the response of `PATCH` (admins): automatic
    /// handling of expired and idle machines. Only machines labd created are ever touched.
    pub struct LifecycleSettings {
        /// Delete machines whose `expires_at` has passed (default on). Off: nothing is
        /// deleted, labd only logs what it would delete.
        pub expiry_enabled: bool,
        /// Stop or hibernate running machines after this many hours without activity (no open
        /// console, no job, no API action on it). 0 = off. Default 4.
        pub idle_stop_hours: u32,
        /// Action taken when a running machine reaches `idle_stop_hours` (`stop` or `hibernate`).
        #[serde(default)]
        pub idle_action: IdleAction,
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
        /// Action taken when a running machine reaches `idle_stop_hours` (`stop` or `hibernate`).
        #[serde(default)]
        #[ts(optional)]
        pub idle_action: Option<IdleAction>,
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
        /// One of the known keys: `team_contact`.
        pub key: String,
        /// The text (Markdown). Empty until an admin sets it.
        pub value: String,
        /// None until an admin first saves it.
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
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
        /// Number of rows to skip (default 0).
        #[serde(default)]
        #[ts(optional)]
        pub offset: Option<u32>,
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
        /// Number of rows to skip (default 0).
        #[serde(default)]
        #[ts(optional)]
        pub offset: Option<u32>,
    }

    /// Offset-based pagination query (`GET /api/machines/{id}/jobs`, `GET /api/machines/{id}/audit`).
    #[derive(Default, IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct PageQuery {
        /// Max items per page (default 25, max 200).
        #[serde(default)]
        #[ts(optional)]
        pub limit: Option<u32>,
        /// Zero-based number of items to skip (default 0).
        #[serde(default)]
        #[ts(optional)]
        pub offset: Option<u32>,
    }

    /// One page of jobs (`GET /api/machines/{id}/jobs`).
    pub struct JobsPage {
        /// Jobs in this page, newest first.
        pub items: Vec<Job>,
        /// Total matching jobs across all pages.
        #[ts(type = "number")]
        pub total: u64,
        /// Effective page size applied (clamped to `1..=200`).
        pub limit: u32,
        /// Zero-based offset applied.
        pub offset: u32,
        /// Whether more items exist beyond this page (`offset + items.len() < total`).
        pub has_more: bool,
    }

    /// One page of audit entries (`GET /api/machines/{id}/audit`).
    pub struct AuditPage {
        /// Audit entries in this page, newest first.
        pub items: Vec<AuditEntry>,
        /// Total matching audit entries across all pages.
        #[ts(type = "number")]
        pub total: u64,
        /// Effective page size applied (clamped to `1..=200`).
        pub limit: u32,
        /// Zero-based offset applied.
        pub offset: u32,
        /// Whether more items exist beyond this page (`offset + items.len() < total`).
        pub has_more: bool,
    }

    /// One row of the audit log (`GET /api/audit`).
    pub struct AuditEntry {
        pub id: i64,
        #[ts(type = "string")]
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
    #[expect(
        clippy::large_enum_variant,
        reason = "SSE Event variants carry full domain DTOs serialized directly to JSON; keeping Machine unboxed preserves ergonomic matching across labd and labctl"
    )]
    #[serde(tag = "type", content = "data", rename_all = "snake_case")]
    pub enum Event {
        /// A job was created or changed (state, message, progress).
        Job(Job),
        /// A machine was created or its state/IP/metadata changed.
        Machine(Machine),
        /// A machine was removed.
        MachineDeleted { id: Uuid },
        /// A compute node connected, disconnected, or updated its capacity/settings.
        Node(crate::NodeInfo),
        /// A fleet worker node rollout started, progressed, paused, resumed, completed, or was cancelled.
        NodeRollout(crate::NodeRolloutStatus),
        /// This client missed events: refetch everything.
        Resync,
    }

    /// Shell interpreter used by `POST /api/machines/{id}/exec`.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum ExecShell {
        /// Windows PowerShell (`powershell.exe -NoProfile -NonInteractive -OutputFormat Text`).
        #[serde(rename = "powershell")]
        PowerShell,
        /// Windows Command Prompt (`cmd.exe /d /s /c`).
        Cmd,
        /// POSIX shell (`/bin/sh -lc`).
        Sh,
    }

    /// `shell` parameter for `POST /api/machines/{id}/exec`: either a boolean (`true` = OS default
    /// shell, `false` = direct argv execution) or an explicit [`ExecShell`] (`"powershell"`,
    /// `"cmd"`, `"sh"`).
    #[derive(Copy, Eq, Hash)]
    #[serde(untagged)]
    pub enum ExecShellOption {
        Bool(bool),
        Shell(ExecShell),
    }

    /// `POST /api/machines/{id}/exec`: run a command inside a running guest via the guest agent.
    pub struct GuestExecRequest {
        /// Executable path when `shell` is `false`, or the shell command string when `shell` is enabled.
        pub command: String,
        /// Arguments passed directly to `command` when `shell` is `false`.
        #[serde(default)]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub args: Vec<String>,
        /// Shell execution mode: `false` (default) for direct argv, `true` for the guest OS default
        /// shell (`sh` on Linux, `powershell` on Windows), or an explicit `"powershell"`, `"cmd"`,
        /// or `"sh"`.
        #[serde(default)]
        #[ts(as = "Option<ExecShellOption>", optional)]
        pub shell: ExecShellOption,
        /// When `true`, execute inside the active logged-in desktop session (e.g. `labadmin`)
        /// instead of the background guest-agent service session (`SYSTEM` / `root`).
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub interactive: bool,
        /// Maximum seconds to wait for the command to exit (default 60, range 1..=600).
        #[serde(default)]
        #[ts(optional)]
        pub timeout_secs: Option<u32>,
    }

    /// `POST /api/machines/{id}/wait-guest`: wait until the machine's QEMU guest agent answers.
    #[derive(Default)]
    pub struct WaitGuestRequest {
        /// Maximum seconds to wait for the guest agent to answer (default 120, range 1..=600).
        #[serde(default)]
        #[ts(optional)]
        pub timeout_secs: Option<u32>,
        /// When `true`, wait up to 25s for the guest agent to stop responding first (reboot in
        /// progress), then wait until it responds again.
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub wait_for_reboot: bool,
    }

    /// Response of `POST /api/machines/{id}/wait-guest`.
    pub struct WaitGuestResponse {
        /// `true` if the guest agent responded before `timeout_secs` elapsed.
        pub ready: bool,
        /// Elapsed wait time in milliseconds.
        pub elapsed_ms: u64,
    }

    /// Response of `POST /api/machines/{id}/exec`.
    pub struct GuestExecResponse {
        /// Process exit code (or `128 + signal` if killed by a signal).
        pub exit_code: i32,
        /// Captured standard output (UTF-8 lossy, capped at 256 KiB).
        pub stdout: String,
        /// Captured standard error (UTF-8 lossy, capped at 256 KiB).
        pub stderr: String,
        /// `true` if `stdout` or `stderr` was truncated by `labd` or the guest agent.
        pub truncated: bool,
    }

    /// `POST /api/machines/{id}/files/push`: write a file inside a running guest.
    pub struct GuestPushFileRequest {
        /// Absolute file path inside the guest.
        pub path: String,
        /// Standard base64-encoded file contents (decoded size at most 16 MiB).
        pub content_base64: String,
    }

    /// `POST /api/machines/{id}/files/pull`: read a file from a running guest.
    pub struct GuestPullFileRequest {
        /// Absolute file path inside the guest.
        pub path: String,
        /// Maximum bytes to return (default 4 MiB, maximum 16 MiB).
        #[serde(default)]
        #[ts(optional)]
        pub max_bytes: Option<u32>,
    }

    /// Response of `POST /api/machines/{id}/files/pull`.
    pub struct GuestPullFileResponse {
        /// Standard base64-encoded file contents (up to `max_bytes`).
        pub content_base64: String,
        /// Total size of the file in the guest in bytes (before any truncation).
        pub size_bytes: u64,
        /// `true` if the file exceeded `max_bytes` and `content_base64` contains only the prefix.
        pub truncated: bool,
    }

    /// Response of `POST /api/machines/{id}/unlock`.
    pub struct UnlockGuestResponse {
        /// `true` if the guest's graphical console session is verified unlocked / signed in.
        pub unlocked: bool,
        /// Mechanism used (`"already_unlocked"`, `"tscon"`, `"loginctl"`, `"send_key"`, or `"failed"`).
        pub method: String,
        /// Human-readable status summary (never contains guest credentials).
        pub detail: String,
    }

    /// `POST /api/machines/{id}/keys`: send keyboard chords and/or text to a running guest's console.
    #[derive(Default)]
    pub struct SendKeysRequest {
        /// Named keys or `+`-joined chords (e.g. `"Enter"`, `"Ctrl+Alt+Delete"`, `"Win+R"`). At most 64.
        #[serde(default)]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub keys: Vec<String>,
        /// Text to type after `keys` (US QWERTY evdev by default; set `unicode_mode` for non-ASCII).
        #[serde(default)]
        #[ts(optional)]
        pub text: Option<String>,
        /// Delay in milliseconds between key events (default 40, max 500).
        #[serde(default)]
        #[ts(optional)]
        pub delay_ms: Option<u32>,
        /// Optional key action (`press`, `down`, `up`, or `hold`); defaults to atomic `press`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub action: Option<KeyAction>,
        /// Optional hold duration in milliseconds when holding keys (clamped by server policy).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub hold_ms: Option<u32>,
        /// Optional strategy for typing `text` (`ascii`, `clipboard`, or `auto`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub unicode_mode: Option<UnicodeMode>,
        /// When `true`, release all currently held keys/modifiers/buttons before (or instead of) sending keys.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub release_all: Option<bool>,
        /// Optional intent narrative recorded in trajectory logs (never includes keystroke text).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub intent: Option<String>,
    }

    /// Response of `POST /api/machines/{id}/keys`.
    pub struct SendKeysResponse {
        /// Total keyboard events (chords + typed characters) delivered to the guest console.
        pub events_sent: u32,
    }

    /// Pointer operation performed by `POST /api/machines/{id}/mouse`.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum MouseAction {
        #[default]
        Click,
        DoubleClick,
        TripleClick,
        RightClick,
        MiddleClick,
        Move,
        MouseDown,
        MouseUp,
        Drag,
        Scroll,
    }

    /// `POST /api/machines/{id}/mouse`: send pointer actions in framebuffer pixel coordinates to a
    /// running guest's virtual USB tablet.
    #[derive(Default)]
    pub struct MouseRequest {
        /// Pointer action to perform at `(x, y)` (or `target_ref`).
        pub action: MouseAction,
        /// Target X coordinate in framebuffer pixels (`0..screen_width`).
        #[serde(default)]
        pub x: u32,
        /// Target Y coordinate in framebuffer pixels (`0..screen_height`).
        #[serde(default)]
        pub y: u32,
        /// Destination X coordinate in pixels (required when `action` is `drag`).
        #[serde(default)]
        #[ts(optional)]
        pub to_x: Option<u32>,
        /// Destination Y coordinate in pixels (required when `action` is `drag`).
        #[serde(default)]
        #[ts(optional)]
        pub to_y: Option<u32>,
        /// Vertical scroll wheel ticks (positive = up, negative = down; in `-20..=20`).
        #[serde(default)]
        #[ts(optional)]
        pub scroll_delta: Option<i32>,
        /// Horizontal scroll wheel ticks (positive = right, negative = left; in `-20..=20`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub scroll_dx: Option<i32>,
        /// Optional modifier keys held during the pointer action (e.g. `["Ctrl"]`, `["Shift"]`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub modifiers: Vec<String>,
        /// Optional epoch-scoped UI element reference from `guest_ui_tree` (e.g. `"e5"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub target_ref: Option<String>,
        /// UI tree snapshot epoch paired with `target_ref` for staleness detection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub epoch: Option<u64>,
        /// Optional intent narrative recorded in trajectory logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub intent: Option<String>,
        /// Optional framebuffer width in pixels (paired with `screen_height`; omitted = auto-detect).
        #[serde(default)]
        #[ts(optional)]
        pub screen_width: Option<u32>,
        /// Optional framebuffer height in pixels (paired with `screen_width`; omitted = auto-detect).
        #[serde(default)]
        #[ts(optional)]
        pub screen_height: Option<u32>,
    }

    /// Response of `POST /api/machines/{id}/mouse`.
    pub struct MouseResponse {
        /// Action performed.
        pub action: MouseAction,
        /// X coordinate in pixels.
        pub x: u32,
        /// Y coordinate in pixels.
        pub y: u32,
        /// Framebuffer width used to scale coordinates.
        pub screen_width: u32,
        /// Framebuffer height used to scale coordinates.
        pub screen_height: u32,
    }

    /// Clipboard operation performed by `POST /api/machines/{id}/clipboard`.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "lowercase")]
    pub enum ClipboardAction {
        /// Read current UTF-8 text from the guest desktop clipboard (capped at 64 KiB).
        Get,
        /// Write UTF-8 text to the guest desktop clipboard (up to 64 KiB), optionally pasting.
        Set,
    }

    /// `POST /api/machines/{id}/clipboard`: read or write the active guest desktop clipboard.
    pub struct ClipboardRequest {
        /// Whether to `get` or `set` the clipboard.
        pub action: ClipboardAction,
        /// UTF-8 text to place on the clipboard (required for `set`, max 65,536 UTF-8 bytes).
        #[serde(default)]
        #[ts(optional)]
        pub text: Option<String>,
        /// When `true` with `action: "set"`, also send `Ctrl+V` after writing the clipboard.
        #[serde(default)]
        #[ts(optional)]
        pub paste: Option<bool>,
    }

    /// Response of `POST /api/machines/{id}/clipboard`.
    pub struct ClipboardResponse {
        /// Action performed.
        pub action: ClipboardAction,
        /// Clipboard text returned for `get` (omitted on `set`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub text: Option<String>,
        /// `true` if `Ctrl+V` was delivered after writing the clipboard.
        pub pasted: bool,
    }

    /// `GET /api/health`
    pub struct Health {
        pub status: String,
        /// Optional server version (omitted from unauthenticated health responses).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        /// This labd's instance id (omitted from unauthenticated health responses).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub instance_id: Option<String>,
    }

    /// Permission scope granted to a Bearer API token.
    #[derive(Copy, Eq, Hash)]
    pub enum TokenScope {
        /// Discovery, capacity, catalog, images, machines, snapshots, jobs, and logs read access.
        #[serde(rename = "lab:read")]
        Read,
        /// Create, start, stop, hibernate, reboot, resize, delete machines, snapshots, base images, and network shaping.
        #[serde(rename = "lab:vm")]
        Vm,
        /// Install, uninstall, check health, collect logs, run actions, and execute admin-curated runbooks.
        #[serde(rename = "lab:packs")]
        Packs,
        /// Execute guest commands, capture screenshots, and push/pull files inside guests.
        #[serde(rename = "lab:guest")]
        Guest,
    }

    /// Metadata for a user's API token (secret is never stored or returned after creation).
    pub struct ApiToken {
        pub id: Uuid,
        pub user_id: Uuid,
        pub name: String,
        /// Non-secret identifier prefix (`lab_<8hex>`).
        pub token_prefix: String,
        pub scopes: Vec<TokenScope>,
        /// Optional server-enforced machine-name prefix (e.g. `ai-`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub machine_prefix: Option<String>,
        /// Optional server-enforced allowlist of `secret_ref`s (`pack:<slug>/<key>` or
        /// `runbook:<slug>/<key>`) this token may inject via `POST /api/machines/{id}/type-secret`.
        /// `None` permits any secret whose manifest sets `allow_type_secret = true` within
        /// machine/OS scope; `Some([])` denies all `type-secret` calls for this token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_secret_refs: Option<Vec<String>>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub expires_at: Option<OffsetDateTime>,
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub last_used_at: Option<OffsetDateTime>,
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub revoked_at: Option<OffsetDateTime>,
    }

    /// `POST /api/tokens`: create a new scoped Bearer API token (human session only).
    #[serde(deny_unknown_fields)]
    pub struct CreateTokenRequest {
        /// Human-readable label, e.g. `work-laptop-claude-code` (1-64 chars).
        pub name: String,
        /// Granted permission scopes (at least one).
        pub scopes: Vec<TokenScope>,
        /// Optional server-enforced machine-name prefix (e.g. `ai-`).
        #[serde(default)]
        #[ts(optional)]
        pub machine_prefix: Option<String>,
        /// Optional server-enforced allowlist of `secret_ref`s (`pack:<slug>/<key>` or
        /// `runbook:<slug>/<key>`) this token may inject via `POST /api/machines/{id}/type-secret`.
        /// Omit (`null`) to allow any manifest-opted-in secret within machine/OS scope; pass `[]`
        /// to deny all `type-secret` calls for this token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub allowed_secret_refs: Option<Vec<String>>,
        /// Days until expiration (default 90, max 365).
        #[serde(default)]
        #[ts(optional)]
        pub expires_in_days: Option<u32>,
    }
}

api_type_no_debug! {
    /// 201 response of `POST /api/tokens`: metadata plus the one-time plaintext token secret.
    pub struct CreateTokenResponse {
        pub token: ApiToken,
        /// Plaintext secret (`lab_<8hex>_<base64url>`). Shown once; never stored in plaintext.
        pub secret: String,
    }
}

impl std::fmt::Debug for CreateTokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateTokenResponse")
            .field("token", &self.token)
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

impl TokenScope {
    /// All supported API token scopes.
    pub const ALL: &[Self] = &[Self::Read, Self::Vm, Self::Packs, Self::Guest];

    /// Wire string representation (e.g. `"lab:read"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "lab:read",
            Self::Vm => "lab:vm",
            Self::Packs => "lab:packs",
            Self::Guest => "lab:guest",
        }
    }
}

impl std::fmt::Display for TokenScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for TokenScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "lab:read" => Ok(Self::Read),
            "lab:vm" => Ok(Self::Vm),
            "lab:packs" => Ok(Self::Packs),
            "lab:guest" => Ok(Self::Guest),
            other => Err(format!(
                "unknown scope '{other}' (expected one of: lab:read, lab:vm, lab:packs, lab:guest)"
            )),
        }
    }
}

impl Default for ExecShellOption {
    fn default() -> Self {
        Self::Bool(false)
    }
}

impl From<bool> for ExecShellOption {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<ExecShell> for ExecShellOption {
    fn from(value: ExecShell) -> Self {
        Self::Shell(value)
    }
}

impl ExecShell {
    /// Wire name (`"powershell"`, `"cmd"`, or `"sh"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PowerShell => "powershell",
            Self::Cmd => "cmd",
            Self::Sh => "sh",
        }
    }
}

impl std::fmt::Display for ExecShell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ExecShell {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "powershell" | "ps" => Ok(Self::PowerShell),
            "cmd" => Ok(Self::Cmd),
            "sh" => Ok(Self::Sh),
            other => Err(format!(
                "unknown shell '{other}' (expected powershell, cmd, or sh)"
            )),
        }
    }
}

impl ExecShellOption {
    /// Whether this request runs through a shell interpreter rather than direct argv.
    pub const fn is_shell(self) -> bool {
        !matches!(self, Self::Bool(false))
    }

    /// Resolve to the concrete [`ExecShell`] for `os` (or `None` for direct argv), rejecting
    /// incompatible OS/shell combinations with a field-scoped `400` validation error.
    pub fn resolve(self, os: OsFamily) -> LabResult<Option<ExecShell>> {
        match (self, os) {
            (Self::Bool(false), _) => Ok(None),
            (Self::Bool(true), OsFamily::Windows) => Ok(Some(ExecShell::PowerShell)),
            (Self::Bool(true), OsFamily::Linux | OsFamily::MacOs) => Ok(Some(ExecShell::Sh)),
            (Self::Shell(sh @ (ExecShell::PowerShell | ExecShell::Cmd)), OsFamily::Windows) => {
                Ok(Some(sh))
            }
            (Self::Shell(ExecShell::Sh), OsFamily::Linux | OsFamily::MacOs) => {
                Ok(Some(ExecShell::Sh))
            }
            (Self::Shell(sh @ (ExecShell::PowerShell | ExecShell::Cmd)), _) => {
                Err(LabError::invalid(
                    format!("shell '{sh}' is only supported on Windows machines"),
                    Some("Use shell: \"sh\" (or shell: true) on Linux/macOS machines."),
                )
                .on_field("shell"))
            }
            (Self::Shell(ExecShell::Sh), OsFamily::Windows) => Err(LabError::invalid(
                "shell 'sh' is not supported on Windows machines",
                Some("Use shell: \"powershell\" or shell: \"cmd\" on Windows machines."),
            )
            .on_field("shell")),
        }
    }
}

#[cfg(test)]
mod exec_shell_tests {
    use super::*;

    #[test]
    fn exec_shell_option_serde_and_os_resolution() {
        let direct: GuestExecRequest = serde_json::from_str(r#"{"command":"/bin/true"}"#).unwrap();
        assert_eq!(direct.shell, ExecShellOption::Bool(false));
        assert!(!direct.interactive);
        assert_eq!(direct.shell.resolve(OsFamily::Linux).unwrap(), None);
        assert_eq!(direct.shell.resolve(OsFamily::Windows).unwrap(), None);

        let legacy_true: GuestExecRequest =
            serde_json::from_str(r#"{"command":"whoami","shell":true}"#).unwrap();
        assert_eq!(
            legacy_true.shell.resolve(OsFamily::Linux).unwrap(),
            Some(ExecShell::Sh)
        );
        assert_eq!(
            legacy_true.shell.resolve(OsFamily::Windows).unwrap(),
            Some(ExecShell::PowerShell)
        );

        let cmd: GuestExecRequest =
            serde_json::from_str(r#"{"command":"quser","shell":"cmd","interactive":true}"#)
                .unwrap();
        assert!(cmd.interactive);
        assert_eq!(
            cmd.shell.resolve(OsFamily::Windows).unwrap(),
            Some(ExecShell::Cmd)
        );
        assert!(cmd.shell.resolve(OsFamily::Linux).is_err());

        let ps: GuestExecRequest =
            serde_json::from_str(r#"{"command":"Get-Date","shell":"powershell"}"#).unwrap();
        assert_eq!(
            ps.shell.resolve(OsFamily::Windows).unwrap(),
            Some(ExecShell::PowerShell)
        );
        assert!(ps.shell.resolve(OsFamily::Linux).is_err());

        let sh: GuestExecRequest =
            serde_json::from_str(r#"{"command":"id","shell":"sh"}"#).unwrap();
        assert_eq!(
            sh.shell.resolve(OsFamily::Linux).unwrap(),
            Some(ExecShell::Sh)
        );
        assert!(sh.shell.resolve(OsFamily::Windows).is_err());
    }

    #[test]
    fn ts_optional_response_fields_omit_none_and_user_disabled_defaults() {
        use utoipa::PartialSchema as _;

        let now = OffsetDateTime::UNIX_EPOCH;
        let id = Uuid::nil();

        // 1. OpenConsoleResponse.recording_id
        let console = serde_json::to_value(OpenConsoleResponse {
            token: "tok".into(),
            protocol: ConsoleProtocol::Vnc,
            ws_url: "/ws".into(),
            expires_in_secs: 60,
            read_only: false,
            recording: false,
            recording_id: None,
            joined: false,
        })
        .unwrap();
        assert!(console.get("recording_id").is_none());

        // 2. ClipboardResponse.text
        let clip = serde_json::to_value(ClipboardResponse {
            action: ClipboardAction::Set,
            text: None,
            pasted: true,
        })
        .unwrap();
        assert!(clip.get("text").is_none());

        // 3. ApiToken.machine_prefix
        let token = serde_json::to_value(ApiToken {
            id,
            user_id: id,
            name: "ci".into(),
            token_prefix: "lab_12345678".into(),
            scopes: vec![TokenScope::Read],
            machine_prefix: None,
            allowed_secret_refs: None,
            created_at: now,
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        })
        .unwrap();
        assert!(token.get("machine_prefix").is_none());
        assert!(token.get("allowed_secret_refs").is_none());

        // 4-6. AuthStatusResponse & LoginResponse
        let auth_status = serde_json::to_value(crate::AuthStatusResponse {
            modes: vec!["local".into()],
            local_enabled: true,
            oidc_enabled: false,
            oidc_provider_name: None,
            bootstrap_required: false,
            allow_insecure_lan_cookie: false,
        })
        .unwrap();
        assert!(auth_status.get("oidc_provider_name").is_none());

        let login = serde_json::to_value(crate::LoginResponse {
            user: None,
            totp_required: true,
            challenge_token: None,
        })
        .unwrap();
        assert!(login.get("user").is_none());
        assert!(login.get("challenge_token").is_none());

        // 7. CatalogOs.min
        let catalog_os = serde_json::to_value(crate::CatalogOs {
            id: "ubuntu-24.04".into(),
            os: OsFamily::Linux,
            name: "Ubuntu".into(),
            description: "desc".into(),
            available: true,
            reason: None,
            minutes: 2,
            variant: String::new(),
            setup: crate::ImageSetup::Download,
            needs: vec![],
            downloadable: true,
            source_page: None,
            build_minutes: None,
            min: None,
            build_from: None,
            ready: crate::Estimate::default(),
            build: None,
            snapshot: crate::Estimate::default(),
            make_image: None,
        })
        .unwrap();
        assert!(catalog_os.get("min").is_none());

        // 8-11. NetShaping & NetworkCondition
        let shaping = serde_json::to_value(crate::NetShaping {
            delay_ms: 100,
            jitter_ms: 0,
            loss_pct: 0.0,
            rate_kbit: None,
        })
        .unwrap();
        assert!(shaping.get("rate_kbit").is_none());

        let cond = serde_json::to_value(crate::NetworkCondition::normal()).unwrap();
        assert!(cond.get("preset").is_none());
        assert!(cond.get("shaping").is_none());
        assert!(cond.get("group").is_none());

        // 12-14. UiWindow & UiElement
        let win = serde_json::to_value(UiWindow {
            title: "Main".into(),
            class_name: None,
            process_name: None,
            x: 0,
            y: 0,
            width: 100,
            height: 100,
            center_x: 50,
            center_y: 50,
            active: true,
        })
        .unwrap();
        assert!(win.get("class_name").is_none());
        assert!(win.get("process_name").is_none());

        let el = serde_json::to_value(UiElement {
            ref_id: None,
            name: "OK".into(),
            control_type: "Button".into(),
            automation_id: None,
            value: None,
            x: 0,
            y: 0,
            width: 50,
            height: 20,
            center_x: 25,
            center_y: 10,
            enabled: true,
            focused: false,
            checked: None,
            selected: None,
            expanded: None,
            children: vec![],
        })
        .unwrap();
        assert!(el.get("automation_id").is_none());

        // Setting.updated_at and User.disabled deserialize cleanly when omitted.
        let setting: Setting =
            serde_json::from_str(r#"{"key":"team_contact","value":"","updated_by":null}"#).unwrap();
        assert!(setting.updated_at.is_none());

        let user: crate::User = serde_json::from_str(
            r#"{
                "id":"00000000-0000-0000-0000-000000000000",
                "login":"alice@example.com",
                "display_name":"Alice",
                "role":"member",
                "quota":{"max_vcpus":4,"max_memory_mib":8192,"max_disk_gib":100,"max_running":2},
                "created_at":"1970-01-01T00:00:00Z"
            }"#,
        )
        .unwrap();
        assert!(!user.disabled);

        // Machine.expires_at deserializes cleanly when omitted.
        let machine_json = serde_json::json!({
            "id": id,
            "name": "vm-1",
            "owner_id": id,
            "owner_login": "alice@example.com",
            "os": "linux",
            "os_variant": "ubuntu-24.04",
            "provider": "libvirt",
            "backend_ref": "testlab-vm-1",
            "state": "stopped",
            "resources": { "vcpus": 2, "memory_mib": 2048, "disk_gib": 24 },
            "ip_address": null,
            "notes": "",
            "shared": false,
            "imported": false,
            "created_at": "1970-01-01T00:00:00Z",
            "state_changed_at": "1970-01-01T00:00:00Z"
        });
        let machine: Machine = serde_json::from_value(machine_json).unwrap();
        assert!(machine.expires_at.is_none());
        assert!(!machine.iso_boot);
        assert!(machine.attached_media.is_empty());
        assert!(machine.hardware.is_none());

        // New ISO / media / hardware response DTOs omit None optional fields.
        let hw = serde_json::to_value(crate::MachineHardwareConfig::default()).unwrap();
        assert_eq!(hw["disk_bus"], "virtio");
        assert!(hw.get("secure_boot").is_none());
        assert!(hw.get("tpm").is_none());

        let media = serde_json::to_value(crate::AttachedMedia {
            target_dev: "sda".into(),
            image_id: None,
            image_name: None,
            boot_order: None,
        })
        .unwrap();
        assert!(media.get("image_id").is_none());
        assert!(media.get("image_name").is_none());
        assert!(media.get("boot_order").is_none());

        let custom_info = serde_json::to_value(crate::CustomImageInfo {
            description: String::new(),
            os: OsFamily::Linux,
            created_by: id,
            created_by_login: "alice".into(),
            source_machine_id: id,
            source_machine_name: "vm-1".into(),
            disk_gib: 24,
            boot_mode: crate::BaseImageBootMode::Raw,
            hardware: None,
        })
        .unwrap();
        assert_eq!(custom_info["boot_mode"], "raw");
        assert!(custom_info.get("hardware").is_none());

        let create_iso: CreateMachineRequest = serde_json::from_value(serde_json::json!({
            "name": "debian-iso",
            "os": "linux",
            "size": "small",
            "iso_image_id": id,
            "disk_bus": "sata",
            "secure_boot": false
        }))
        .unwrap();
        assert!(create_iso.os_variant.is_empty());
        assert_eq!(create_iso.iso_image_id, Some(id));
        assert_eq!(create_iso.disk_bus, Some(crate::DiskBus::Sata));
        assert_eq!(create_iso.secure_boot, Some(false));
        assert_eq!(create_iso.tpm, None);
        assert_eq!(create_iso.attach_virtio_win, None);

        // OpenAPI OffsetDateTime fields retain native `format: date-time`.
        let audit_schema = serde_json::to_value(AuditEntry::schema()).unwrap();
        assert_eq!(audit_schema["properties"]["at"]["format"], "date-time");
        let token_schema = serde_json::to_value(ApiToken::schema()).unwrap();
        assert_eq!(
            token_schema["properties"]["created_at"]["format"],
            "date-time"
        );
        let expires_str = token_schema["properties"]["expires_at"].to_string();
        assert!(
            expires_str.contains("date-time"),
            "expected date-time format on optional OffsetDateTime schema, got {expires_str}"
        );
    }
}
