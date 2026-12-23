//! Core Testlab domain entities shared across `labd`, `labctl`, providers, and the web UI.
//!
//! Every struct and enum exported here derives `serde`, `utoipa::ToSchema`, and `ts_rs::TS`
//! via `api_type!`, keeping OpenAPI and generated TypeScript contracts aligned with Rust.

use time::OffsetDateTime;
use uuid::Uuid;

api_type! {
    /// Operating-system family — drives icons, templates, and software pack support.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum OsFamily { Windows, Linux, MacOs }

    /// Which backend runs a machine.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum ProviderKind { Libvirt, Container, Tart }

    /// Lifecycle state shown on every machine card. `Hibernated`: memory state was saved
    /// to disk (no RAM or vCPUs held, still counts toward disk quota); starting resumes
    /// where it left off, force-stopping discards the saved state. `Archived`: it only
    /// exists as a self-contained copy in the archive (no VM, no RAM, not counted in the
    /// disk quota); restore it to use it again.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum MachineState { Creating, Stopped, Starting, Running, Paused, Hibernated, Stopping, Deleting, Error, Unknown, Archived }

    /// User permission tier enforced across REST, SSE, console, and MCP routes.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum Role {
        /// Full cluster administration: users, roles, invites, groups, auth, audit log, and all resources.
        Admin,
        /// Infrastructure and fleet operations: nodes, images, webhooks, system health, retention, and global software.
        Operator,
        /// Standard lab user: create and manage own machines, snapshots, and personal packs/runbooks.
        Member,
        /// Read-only observer: view permitted machines, metrics, recordings, and view-only consoles.
        Viewer,
    }

    /// Visibility scope of a machine on the fleet listing and SSE stream.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum MachineVisibility {
        /// Visible only to the owner, direct collaborators, operators, and admins.
        #[default]
        Private,
        /// Visible to members of the machine's assigned group (plus owner, direct shares, operators, and admins).
        Group,
        /// Visible to every signed-in user.
        Everyone,
    }

    /// Access level granted to a directly shared machine collaborator.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum MachineShareAccess {
        /// Read-only visibility, metrics, recordings, and view-only console access.
        #[default]
        View,
        /// Full interactive control (start, stop, restart, console input, snapshots, packs, runbooks).
        Control,
    }

    /// One direct user share attached to a [`Machine`].
    #[derive(Eq)]
    pub struct MachineShare {
        pub user_id: Uuid,
        pub user_login: String,
        pub user_display_name: String,
        pub access: MachineShareAccess,
    }

    /// Input entry for replacing direct machine shares via `PATCH /api/machines/{id}`.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct MachineShareInput {
        pub user_id: Uuid,
        #[serde(default)]
        pub access: MachineShareAccess,
    }

    /// Role held by a user inside a project/team [`Group`].
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum GroupRole {
        /// Can manage group membership and coordinate group resources.
        Manager,
        /// Standard member of the group.
        #[default]
        Member,
    }

    /// Compact group membership embedded on [`User`].
    #[derive(Eq)]
    pub struct GroupMembershipSummary {
        pub group_id: Uuid,
        pub group_slug: String,
        pub group_name: String,
        pub group_role: GroupRole,
    }

    /// Optional resource quota caps applied to a [`Group`].
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct GroupQuota {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_vcpus: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_memory_mib: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_disk_gib: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_running: Option<u32>,
    }

    /// Project/team group record (`GET /api/groups`).
    #[derive(Eq)]
    pub struct Group {
        pub id: Uuid,
        pub slug: String,
        pub name: String,
        #[serde(default)]
        pub description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub quota: Option<GroupQuota>,
        #[serde(default)]
        pub member_count: u32,
        #[serde(default)]
        pub machine_count: u32,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// One member of a [`Group`] (`GET /api/groups/{id}/members`).
    #[derive(Eq)]
    pub struct GroupMember {
        pub user_id: Uuid,
        pub user_login: String,
        pub user_display_name: String,
        pub user_role: Role,
        pub group_role: GroupRole,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub added_at: OffsetDateTime,
    }

    /// `POST /api/groups` (admin human session only).
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct CreateGroupRequest {
        pub slug: String,
        pub name: String,
        #[serde(default)]
        pub description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub quota: Option<GroupQuota>,
    }

    /// `PATCH /api/groups/{id}` (admin human session only); omitted fields are unchanged.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct UpdateGroupRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub slug: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub quota: Option<GroupQuota>,
        /// When `true`, remove the group's optional quota cap.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub clear_quota: Option<bool>,
    }

    /// `POST /api/groups/{id}/members` (admin human session only).
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct AddGroupMemberRequest {
        pub user_id: Uuid,
        #[serde(default)]
        pub group_role: GroupRole,
    }

    /// `PATCH /api/groups/{id}/members/{user_id}` (admin human session only).
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct UpdateGroupMemberRequest {
        pub group_role: GroupRole,
    }

    /// Compact non-sensitive user record used in sharing pickers (`GET /api/users/directory`).
    #[derive(Eq)]
    pub struct UserSummary {
        pub id: Uuid,
        pub login: String,
        pub display_name: String,
        pub role: Role,
    }

    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum ConsoleProtocol { Vnc, Spice, Rdp, Ssh, Webrtc }

    /// Primary system disk controller bus for KVM/libvirt machines.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum DiskBus {
        /// Paravirtualized VirtIO block device (`vda`); fastest I/O (requires VirtIO drivers on Windows).
        #[default]
        Virtio,
        /// Emulated AHCI SATA disk (`sda`); works out of the box with any OS installer.
        Sata,
    }

    /// KVM hardware configuration overrides persisted on a machine or custom base image.
    #[derive(Default, Eq)]
    pub struct MachineHardwareConfig {
        /// Primary system disk controller bus (`virtio` or `sata`).
        #[serde(default)]
        pub disk_bus: DiskBus,
        /// UEFI Secure Boot override (`None` = OS default: `true` for Windows, `false` for Linux).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub secure_boot: Option<bool>,
        /// Emulated TPM 2.0 override (`None` = OS default: `true` for Windows, `false` for Linux).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub tpm: Option<bool>,
        /// Attach virtual IPMI thermal sensor BMC hardware (`None` = disabled).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub thermal_sensors: Option<bool>,
        /// Attach virtual ACPI battery and AC adapter hardware (`None` = disabled).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub battery: Option<bool>,
    }

    /// One virtual optical drive (CD-ROM) slot attached to a machine.
    #[derive(Eq)]
    pub struct AttachedMedia {
        /// Libvirt target device name (e.g. `"sda"`, `"sdb"`).
        pub target_dev: String,
        /// Library ISO image ID currently inserted, if any (`None` = empty tray).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub image_id: Option<Uuid>,
        /// Display name of the inserted ISO image, resolved from the image library.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub image_name: Option<String>,
        /// Firmware boot priority order (`Some(1)` for the primary bootable optical drive).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub boot_order: Option<u32>,
    }

    /// Size presets offered in the "New machine" wizard.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum SizePreset { Small, Medium, Large, Custom }

    pub struct Resources {
        pub vcpus: u32,
        pub memory_mib: u64,
        pub disk_gib: u64,
    }

    /// Live resource usage of a running machine (in-memory, sampled from the hypervisor).
    pub struct MachineStats {
        /// Guest CPU utilization (`0.0..=100.0`), normalized to allocated vCPUs so 1 busy
        /// core on a 2-vCPU VM reports `50.0`.
        pub cpu_pct: f32,
        /// Live guest RAM used in MiB when reported by balloon/guest stats (`None` if
        /// unavailable).
        pub memory_used_mib: Option<u64>,
        /// Guest allocated RAM in MiB.
        pub memory_total_mib: u64,
        /// Host disk space used by the machine's own disks in bytes (`None` if unavailable).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub disk_used_bytes: Option<u64>,
    }

    /// One timestamped resource sample for a running machine (`GET /api/machines/{id}/metrics`).
    pub struct MachineMetricsPoint {
        /// Sample capture timestamp (UTC).
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub ts: OffsetDateTime,
        /// Guest CPU utilization (`0.0..=100.0`), normalized to allocated vCPUs.
        pub cpu_pct: f32,
        /// Live guest RAM used in MiB, when reported by balloon/guest stats.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub memory_used_mib: Option<u64>,
        /// Guest allocated RAM in MiB.
        pub memory_total_mib: u64,
        /// Host disk space used by the machine's own disks in bytes, when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub disk_used_bytes: Option<u64>,
    }

    /// Recent resource telemetry history for a machine (`GET /api/machines/{id}/metrics`).
    pub struct MachineMetricsHistory {
        /// Target machine ID.
        pub machine_id: Uuid,
        /// Chronologically ordered resource samples (oldest first).
        pub points: Vec<MachineMetricsPoint>,
    }

    /// `POST /api/machines/{id}/move`: migrate a machine to another compatible compute node.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct MoveMachineRequest {
        /// Destination compute node identifier.
        pub target_node_id: String,
        /// When `true` and the machine was running before migration, start it on the target node
        /// once transfer completes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub keep_running: Option<bool>,
        /// Required (`true`) to move a machine out of an isolated L2 network shared with sibling
        /// machines still running on the source node.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub force_break_isolated: Option<bool>,
    }

    /// Event category that can trigger an outbound webhook notification.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum WebhookEventKind {
        /// An automated agent paused and requested human-in-the-loop approval or intervention.
        HitlRequested,
        /// A compute worker node disconnected or timed out.
        NodeOffline,
        /// A compute worker node connected or came back online.
        NodeOnline,
        /// Free disk space on a compute node dropped below the warning threshold.
        NodeDiskLow,
        /// Host load or CPU pressure on a compute node exceeded the warning threshold.
        NodeHighLoad,
        /// A machine is approaching its automatic expiration timestamp.
        MachineExpiring,
        /// A background job transitioned to the `failed` state.
        JobFailed,
        /// A worker node update failed or was rolled back.
        NodeUpdateFailed,
        /// A worker node update completed and passed verification.
        NodeUpdateSucceeded,
    }

    /// Outbound HTTP payload format for a webhook endpoint.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum WebhookFormat {
        /// Standard Testlab JSON event envelope (signed with HMAC-SHA256 when a secret is set).
        #[default]
        Generic,
        /// Slack incoming webhook payload.
        Slack,
        /// Discord webhook embed payload.
        Discord,
    }

    /// Configured outbound webhook endpoint (`GET /api/webhooks`).
    #[derive(Eq)]
    pub struct WebhookEndpoint {
        pub id: Uuid,
        /// Human-friendly display name (e.g. `"Ops Slack"`).
        pub name: String,
        /// Destination webhook URL.
        pub url: String,
        /// Outbound payload format (`generic`, `slack`, or `discord`).
        pub format: WebhookFormat,
        /// Whether a signing secret is configured (the secret itself is never returned).
        pub has_secret: bool,
        /// Event kinds subscribed to by this webhook.
        pub events: Vec<WebhookEventKind>,
        /// Whether deliveries to this endpoint are active.
        pub enabled: bool,
        /// User who created this webhook (omitted if that user was deleted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub created_by: Option<Uuid>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// One recorded outbound webhook delivery attempt (`GET /api/webhooks/{id}/deliveries`).
    #[derive(Eq)]
    pub struct WebhookDelivery {
        pub id: Uuid,
        pub webhook_id: Uuid,
        /// Event kind name (e.g. `"node_offline"` or `"test"`).
        pub event: String,
        /// HTTP status code returned by the remote endpoint (omitted on network/timeout error).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub status_code: Option<u16>,
        /// `true` when the remote endpoint returned a 2xx response.
        pub ok: bool,
        /// Truncated error summary when delivery failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub error: Option<String>,
        /// Total round-trip delivery duration in milliseconds.
        pub duration_ms: u32,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
    }

    /// Response of `POST /api/webhooks/{id}/test`: result of sending a synthetic test payload.
    #[derive(Eq)]
    pub struct WebhookTestResponse {
        /// `true` if the endpoint accepted the test delivery with a 2xx status.
        pub ok: bool,
        /// HTTP status code returned by the remote endpoint, if a response was received.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub status_code: Option<u16>,
        /// Round-trip request duration in milliseconds.
        pub duration_ms: u32,
        /// Error summary when delivery failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub error: Option<String>,
    }

    /// `GET /api/host/retention` and response of `PATCH /api/host/retention`: automatic data
    /// retention and orphan artifact garbage-collection policies.
    #[derive(Eq)]
    pub struct RetentionSettings {
        /// Finished jobs older than this many days are pruned (`0` = keep forever).
        pub job_retention_days: u32,
        /// Console `.guac` recordings older than this many days are deleted (`0` = keep forever).
        pub recording_retention_days: u32,
        /// CUA trajectory events older than this many days are pruned (`0` = keep forever).
        pub trajectory_retention_days: u32,
        /// Resolved HITL approval records older than this many days are pruned (`0` = keep forever).
        pub hitl_retention_days: u32,
        /// When `true`, periodically remove unreferenced orphan artifact blobs from storage.
        pub orphan_gc_enabled: bool,
    }

    /// `PATCH /api/host/retention` (admin human session only); omitted fields are unchanged.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct UpdateRetentionRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub job_retention_days: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub recording_retention_days: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub trajectory_retention_days: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub hitl_retention_days: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub orphan_gc_enabled: Option<bool>,
    }

    /// Operational health state of a controller subsystem or overall deployment.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum ComponentStatus {
        /// Subsystem is healthy and operating within normal thresholds.
        #[default]
        Ok,
        /// Subsystem is reachable or partially functional, but degraded.
        Degraded,
        /// Subsystem is unreachable or non-functional.
        Down,
    }

    /// Health probe outcome for one controller subsystem (database, storage, `guacd`, nodes).
    #[derive(Eq)]
    pub struct ComponentHealth {
        /// Stable subsystem identifier (e.g. `"database"`, `"storage"`, `"guacd"`, `"nodes"`).
        pub name: String,
        /// Current operational state (`ok`, `degraded`, or `down`).
        pub status: ComponentStatus,
        /// Probe round-trip latency in milliseconds, when measured.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub latency_ms: Option<u64>,
        /// Optional human-readable diagnostic summary.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub detail: Option<String>,
    }

    /// Deep readiness and subsystem health report (`GET /api/health/system` / `GET /api/ready`).
    #[derive(Eq)]
    pub struct SystemHealthReport {
        /// Aggregate status rolled up across all checked components.
        pub status: ComponentStatus,
        /// Controller version string.
        pub version: String,
        /// Controller uptime in seconds since process startup.
        pub uptime_secs: u64,
        /// Individual subsystem health probe results.
        pub components: Vec<ComponentHealth>,
        /// UTC timestamp when this report was assembled.
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub checked_at: OffsetDateTime,
    }

    /// One live browser console session connected to a machine (in-memory).
    pub struct ActiveConsoleSession {
        pub session_id: Uuid,
        pub user_login: String,
        pub read_only: bool,
        pub protocol: ConsoleProtocol,
        /// Recording id when this session is being captured to a `.guac` file.
        #[serde(default)]
        pub recording_id: Option<Uuid>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub started_at: OffsetDateTime,
    }

    /// A recorded browser console session (`.guac` Guacamole instruction stream stored on disk).
    pub struct ConsoleRecording {
        pub id: Uuid,
        pub machine_id: Uuid,
        pub machine_name: String,
        /// Login of the user who started the recorded console session.
        pub started_by: String,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub started_at: OffsetDateTime,
        /// When the recorded session ended (`None` while still recording).
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub ended_at: Option<OffsetDateTime>,
        /// Duration in seconds (`None` while still recording).
        #[serde(default)]
        pub duration_secs: Option<u64>,
        /// Size of the `.guac` file on disk in bytes.
        pub size_bytes: u64,
        pub protocol: ConsoleProtocol,
        /// `true` if capture stopped early upon reaching the configured maximum recording size.
        #[serde(default)]
        pub capped: bool,
    }

    pub struct User {
        pub id: Uuid,
        /// User email / login name, e.g. alice@example.com
        pub login: String,
        pub display_name: String,
        pub role: Role,
        pub quota: Quota,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        /// `true` when an admin has disabled this account (blocks sign-in and revokes sessions/tokens).
        #[serde(default)]
        pub disabled: bool,
        /// Groups this user belongs to.
        #[serde(default)]
        pub groups: Vec<GroupMembershipSummary>,
    }

    pub struct Quota {
        pub max_vcpus: u32,
        pub max_memory_mib: u64,
        pub max_disk_gib: u64,
        pub max_running: u32,
    }

    pub struct Machine {
        pub id: Uuid,
        pub name: String,
        pub owner_id: Uuid,
        /// Owner's login email, for display.
        pub owner_login: String,
        pub os: OsFamily,
        /// Catalog id, e.g. "win11-24h2", "ubuntu-24.04-desktop"
        pub os_variant: String,
        pub provider: ProviderKind,
        /// Compute node id hosting this machine (e.g. `"kvm-main"`, `"mbp-m4"`).
        #[serde(default)]
        pub node_id: String,
        /// Human-friendly display name of the compute node hosting this machine.
        #[serde(default)]
        pub node_name: String,
        /// The backend's own handle (libvirt domain name, container id, tart VM name).
        pub backend_ref: String,
        pub state: MachineState,
        pub resources: Resources,
        /// Managed software packs recorded on this machine (ADR-0008).
        #[serde(default)]
        pub packs: Vec<crate::MachinePackSummary>,
        pub ip_address: Option<String>,
        pub notes: String,
        /// Shared with the whole team: every member can open and use it (start, stop,
        /// restart, console, take snapshots). Deleting it, reverting to a snapshot, and
        /// changing sharing stay restricted to the owner and admins. Every member can
        /// *see* every machine either way.
        pub shared: bool,
        /// Adopted from a pre-existing backend machine Testlab didn't create
        /// (labd won't delete these).
        pub imported: bool,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        /// When labd deletes it automatically, unless the owner or an admin extends or
        /// clears the date (`PUT /api/machines/{id}/expiry`). Only machines labd created
        /// ever delete themselves, and only while automatic deletion is enabled
        /// (`GET /api/host/lifecycle`).
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub expires_at: Option<OffsetDateTime>,
        /// Never stopped for being idle, e.g. for long-running tests. Owner or admin
        /// (`PUT /api/machines/{id}/keep-running`).
        #[serde(default)]
        pub keep_running: bool,
        /// Last time someone did something with it through Testlab (an API action, a
        /// console session ending, a job finishing). None until then.
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub last_activity_at: Option<OffsetDateTime>,
        /// When labd stops or hibernates it for being idle if nothing happens before then. None
        /// when idle action cannot trigger: idle stop is off, Keep running is on, it isn't
        /// running, labd didn't create it, or a console is open or a job is running on it.
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub idle_stop_at: Option<OffsetDateTime>,
        /// Set while stopped or hibernated because labd automatically stopped/hibernated it
        /// after this many idle hours; `None` otherwise (manual action or running again).
        #[serde(default)]
        pub idle_stopped_hours: Option<u32>,
        /// When `state` last changed (e.g. "running since").
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub state_changed_at: OffsetDateTime,
        /// Host disk space its own disks actually take (GiB; a linked clone only counts
        /// what it changed). Best effort: None when the backend can't tell.
        #[serde(default)]
        pub disk_used_gib: Option<f64>,
        /// Set while it's archived (`state == archived`): where the copy is and how big.
        #[serde(default)]
        pub archive: Option<crate::MachineArchive>,
        /// Active network condition: normal, offline, isolated, or slow. Persisted across
        /// stops and reapplied whenever the machine starts, restarts, or reverts to a
        /// snapshot.
        #[serde(default)]
        pub network_condition: crate::NetworkCondition,
        /// Why the condition couldn't be applied the last time labd tried (None = it is in
        /// effect, or the machine isn't running).
        #[serde(default)]
        pub network_error: Option<String>,
        /// Live guest CPU and RAM usage while running (in-memory; omitted when not running
        /// or not yet sampled).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub stats: Option<MachineStats>,
        /// Active browser console sessions connected to this machine (in-memory; omitted when
        /// no console is open).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<ActiveConsoleSession>>", optional)]
        pub active_consoles: Vec<ActiveConsoleSession>,
        /// Source machine ID if this machine was forked/cloned from another machine.
        #[serde(default)]
        pub forked_from_machine_id: Option<Uuid>,
        /// Source machine display name at the time of forking (kept even if the source is deleted).
        #[serde(default)]
        pub forked_from_machine_name: Option<String>,
        /// Source snapshot name if this machine was forked from a specific snapshot.
        #[serde(default)]
        pub forked_from_snapshot: Option<String>,
        /// `true` when this machine was created by booting an installer ISO onto a blank disk
        /// (interactive installation over the console; no Testlab-generated guest account).
        #[serde(default)]
        pub iso_boot: bool,
        /// Library ISO(s) currently mounted in the machine's virtual optical drive(s).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<AttachedMedia>>", optional)]
        pub attached_media: Vec<AttachedMedia>,
        /// Effective KVM hardware configuration (disk bus, Secure Boot, TPM overrides).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub hardware: Option<MachineHardwareConfig>,
        /// Virtual thermal sensor configuration and current readings (omitted when disabled).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub thermal: Option<crate::ThermalConfig>,
        /// Virtual ACPI battery and AC adapter configuration and current state (omitted when disabled).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub battery: Option<crate::BatteryConfig>,
        /// Attached physical USB Wi-Fi adapter passthrough lease (omitted when none attached).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub wifi: Option<crate::MachineWifiAttachment>,
        /// Visibility scope (`private`, `group`, or `everyone`).
        #[serde(default)]
        pub visibility: MachineVisibility,
        /// Optional project/team group associated with this machine.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub group_id: Option<Uuid>,
        /// Display name of the associated group, when `group_id` is set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub group_name: Option<String>,
        /// Validated lowercase slug tags attached to this machine.
        #[serde(default)]
        pub tags: Vec<String>,
        /// Direct per-user collaborator shares attached to this machine.
        #[serde(default)]
        pub shares: Vec<MachineShare>,
        /// Whether the requesting caller can control/mutate this machine (start, stop, console input).
        #[serde(default)]
        pub can_control: bool,
    }

    pub struct Snapshot {
        pub name: String,
        pub description: String,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        pub is_current: bool,
        /// Login of whoever took it through Testlab; None if it was taken outside Testlab.
        #[serde(default)]
        pub created_by: Option<String>,
        /// Host disk space it takes, best effort; None when the backend can't tell.
        #[serde(default)]
        pub size_bytes: Option<u64>,
        /// Software pack states recorded when this snapshot was taken.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<crate::SnapshotPackState>>", optional)]
        pub packs_snapshot: Vec<crate::SnapshotPackState>,
        /// Pack IDs present in this snapshot (used for `clean` and revert-reinstall diffing).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<Uuid>>", optional)]
        pub clean_packs: Vec<Uuid>,
    }

    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum JobKind {
        CreateMachine, DeleteMachine, StartMachine, StopMachine, Hibernate, RebootMachine,
        DownloadImage, BuildGolden,
        InstallPack, UninstallPack, CheckPackHealth, CollectPackLogs, RunPackAction, RunRunbook,
        Snapshot, Revert, DeleteSnapshot,
        ArchiveMachine, RestoreMachine, BackupImage, RestoreImage,
        /// Generalize a machine into a reusable custom base image.
        MakeImage,
        /// Change a machine's CPU, memory, and/or disk allocation.
        ResizeMachine,
        /// Fork/clone an existing machine or snapshot into a new independent machine.
        Clone,
        /// Attach or swap optical media (ISO) on a machine's virtual CD-ROM drive.
        UpdateMedia,
        /// Update a remote compute worker node binary and verify its health after restart.
        UpdateNode,
    }

    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum JobState { Queued, Running, Succeeded, Failed, Cancelled }

    /// A long-running operation. Streamed to the UI over SSE.
    pub struct Job {
        pub id: Uuid,
        pub kind: JobKind,
        pub state: JobState,
        pub machine_id: Option<Uuid>,
        /// Snapshot of the target machine's name (preserved after machine deletion for job lookups).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub machine_name: Option<String>,
        /// Whether the target machine was imported (preserved after machine deletion for prefix/scope checks).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub machine_imported: Option<bool>,
        /// User who initiated the job (`None` for autonomous system-initiated jobs such as auto node updates).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub user_id: Option<Uuid>,
        /// Human-readable current step, e.g. "Downloading Windows 11 (3.1 of 6.2 GB)"
        pub message: String,
        /// 0.0..=1.0 when known
        pub progress: Option<f32>,
        pub eta_seconds: Option<u64>,
        /// 0-based index of the current step, for jobs that report steps (see `steps`).
        #[serde(default)]
        pub step_index: Option<u32>,
        /// How many steps the job has; None for jobs without steps.
        #[serde(default)]
        pub step_count: Option<u32>,
        /// Label of the current step, e.g. "Copying the image".
        #[serde(default)]
        pub step_label: Option<String>,
        /// Every step's label, in order (empty for jobs without steps).
        #[serde(default)]
        pub steps: Vec<String>,
        pub error: Option<ApiError>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
    }

    /// Body of every non-2xx API response.
    pub struct ApiError {
        pub code: String,
        pub message: String,
        /// What the user should do about it.
        pub hint: Option<String>,
        /// The request field the error is about (validation errors), as named in the
        /// request body, e.g. `"tenant"` or `"windows.command"`. The UI marks that field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub field: Option<String>,
    }

    /// Host / cluster capacity for the capacity meter and admission control.
    pub struct HostCapacity {
        /// The controller host's name, e.g. "labhost".
        pub hostname: String,
        pub memory_total_mib: u64,
        pub memory_available_mib: u64,
        /// Memory held back for non-lab services (media stack, LLMs). Starts as labd's
        /// `memory_reserve_mib` config; admins change it with `PATCH /api/host`.
        pub memory_reserved_mib: u64,
        pub disk_total_gib: u64,
        pub disk_free_gib: u64,
        pub cpu_threads: u32,
        /// Where Testlab keeps things (data, library, archive): space, and whether each
        /// location is usable right now (e.g. its USB drive is plugged in and mounted).
        #[serde(default)]
        pub storage: Vec<crate::StorageLocation>,
        /// Compute nodes connected to or enrolled on this `labd` controller.
        #[serde(default)]
        pub nodes: Vec<crate::NodeInfo>,
        /// Active controller artifact storage backend (`local_fs` or `object_store`).
        #[serde(default)]
        pub storage_backend: crate::StorageBackendKind,
    }

    /// One line of a job's log (`GET /api/jobs/{id}/log`).
    pub struct JobLogLine {
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub at: OffsetDateTime,
        pub message: String,
    }
}

/// Alias for multi-node cluster capacity responses (`GET /api/host/capacity`).
pub type ClusterCapacity = HostCapacity;

impl Role {
    /// All supported user roles in descending privilege order.
    pub const ALL: &[Self] = &[Self::Admin, Self::Operator, Self::Member, Self::Viewer];

    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Operator => "operator",
            Self::Member => "member",
            Self::Viewer => "viewer",
        }
    }

    /// Returns `true` if this role is [`Role::Admin`].
    pub const fn is_admin(self) -> bool {
        matches!(self, Self::Admin)
    }

    /// Returns `true` if this role is [`Role::Admin`] or [`Role::Operator`].
    pub const fn is_operator_or_admin(self) -> bool {
        matches!(self, Self::Admin | Self::Operator)
    }

    /// Returns `true` if this role is read-only [`Role::Viewer`].
    pub const fn is_viewer(self) -> bool {
        matches!(self, Self::Viewer)
    }

    /// Returns `true` if this role can manage cluster infrastructure (nodes, images, webhooks, retention, global software).
    pub const fn can_manage_infra(self) -> bool {
        self.is_operator_or_admin()
    }

    /// Returns `true` if this role can create and mutate machines (all roles except [`Role::Viewer`]).
    pub const fn can_write_machines(self) -> bool {
        !self.is_viewer()
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "admin" => Ok(Self::Admin),
            "operator" => Ok(Self::Operator),
            "member" => Ok(Self::Member),
            "viewer" => Ok(Self::Viewer),
            other => Err(format!(
                "unknown role '{other}' (expected admin, operator, member, or viewer)"
            )),
        }
    }
}

impl MachineVisibility {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Group => "group",
            Self::Everyone => "everyone",
        }
    }
}

impl std::fmt::Display for MachineVisibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for MachineVisibility {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "private" => Ok(Self::Private),
            "group" => Ok(Self::Group),
            "everyone" => Ok(Self::Everyone),
            other => Err(format!(
                "unknown machine visibility '{other}' (expected private, group, or everyone)"
            )),
        }
    }
}

impl MachineShareAccess {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Control => "control",
        }
    }
}

impl std::fmt::Display for MachineShareAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for MachineShareAccess {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "view" => Ok(Self::View),
            "control" => Ok(Self::Control),
            other => Err(format!(
                "unknown machine share access '{other}' (expected view or control)"
            )),
        }
    }
}

impl GroupRole {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manager => "manager",
            Self::Member => "member",
        }
    }
}

impl std::fmt::Display for GroupRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GroupRole {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "manager" => Ok(Self::Manager),
            "member" => Ok(Self::Member),
            other => Err(format!(
                "unknown group role '{other}' (expected manager or member)"
            )),
        }
    }
}

impl Resources {
    pub fn preset(p: &SizePreset, os: &OsFamily) -> Option<Self> {
        Some(match (p, os) {
            (SizePreset::Small, OsFamily::Windows) => Self {
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 64,
            },
            (SizePreset::Medium, OsFamily::Windows) => Self {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 80,
            },
            (SizePreset::Large, OsFamily::Windows) => Self {
                vcpus: 8,
                memory_mib: 16384,
                disk_gib: 128,
            },
            (SizePreset::Small, OsFamily::MacOs) => Self {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 50,
            },
            (SizePreset::Medium, OsFamily::MacOs) => Self {
                vcpus: 6,
                memory_mib: 12288,
                disk_gib: 64,
            },
            (SizePreset::Small, OsFamily::Linux) => Self {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 24,
            },
            (SizePreset::Medium, OsFamily::Linux) => Self {
                vcpus: 4,
                memory_mib: 4096,
                disk_gib: 40,
            },
            (SizePreset::Large, OsFamily::MacOs | OsFamily::Linux) => Self {
                vcpus: 8,
                memory_mib: 16384,
                disk_gib: 80,
            },
            (SizePreset::Custom, _) => return None,
        })
    }
}

impl From<&crate::LabError> for ApiError {
    fn from(e: &crate::LabError) -> Self {
        Self {
            code: e.code().to_owned(),
            message: e.to_string(),
            hint: e.hint().map(str::to_owned),
            field: e.field().map(str::to_owned),
        }
    }
}

api_type_no_debug! {
    /// `POST /api/webhooks` (admin human session only): register an outbound webhook endpoint.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct CreateWebhookRequest {
        /// Display name (1-64 chars).
        pub name: String,
        /// Destination URL.
        pub url: String,
        /// Outbound payload format (default `generic`).
        #[serde(default)]
        pub format: WebhookFormat,
        /// Optional shared HMAC-SHA256 signing secret (stored encrypted; never returned).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub secret: Option<String>,
        /// Event kinds to subscribe to (at least one).
        pub events: Vec<WebhookEventKind>,
        /// Whether the webhook starts enabled (default `true`).
        #[serde(default = "crate::default_true")]
        #[ts(as = "Option<bool>", optional)]
        pub enabled: bool,
    }

    /// `PATCH /api/webhooks/{id}` (admin human session only); omitted fields are unchanged.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct UpdateWebhookRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub format: Option<WebhookFormat>,
        /// Replace the signing secret (`Some("")` clears it; omit to keep existing secret).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub secret: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub events: Option<Vec<WebhookEventKind>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub enabled: Option<bool>,
    }
}

impl std::fmt::Debug for CreateWebhookRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateWebhookRequest")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("format", &self.format)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .field("events", &self.events)
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl std::fmt::Debug for UpdateWebhookRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateWebhookRequest")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("format", &self.format)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .field("events", &self.events)
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl Default for RetentionSettings {
    fn default() -> Self {
        Self {
            job_retention_days: 90,
            recording_retention_days: 30,
            trajectory_retention_days: 30,
            hitl_retention_days: 90,
            orphan_gc_enabled: true,
        }
    }
}

impl WebhookEventKind {
    /// All supported outbound webhook event kinds.
    pub const ALL: &[Self] = &[
        Self::HitlRequested,
        Self::NodeOffline,
        Self::NodeOnline,
        Self::NodeDiskLow,
        Self::NodeHighLoad,
        Self::MachineExpiring,
        Self::JobFailed,
        Self::NodeUpdateFailed,
        Self::NodeUpdateSucceeded,
    ];

    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HitlRequested => "hitl_requested",
            Self::NodeOffline => "node_offline",
            Self::NodeOnline => "node_online",
            Self::NodeDiskLow => "node_disk_low",
            Self::NodeHighLoad => "node_high_load",
            Self::MachineExpiring => "machine_expiring",
            Self::JobFailed => "job_failed",
            Self::NodeUpdateFailed => "node_update_failed",
            Self::NodeUpdateSucceeded => "node_update_succeeded",
        }
    }
}

impl std::fmt::Display for WebhookEventKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for WebhookEventKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "hitl_requested" => Ok(Self::HitlRequested),
            "node_offline" => Ok(Self::NodeOffline),
            "node_online" => Ok(Self::NodeOnline),
            "node_disk_low" => Ok(Self::NodeDiskLow),
            "node_high_load" => Ok(Self::NodeHighLoad),
            "machine_expiring" => Ok(Self::MachineExpiring),
            "job_failed" => Ok(Self::JobFailed),
            "node_update_failed" => Ok(Self::NodeUpdateFailed),
            "node_update_succeeded" => Ok(Self::NodeUpdateSucceeded),
            other => Err(format!("unknown webhook event kind '{other}'")),
        }
    }
}

impl WebhookFormat {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Generic => "generic",
            Self::Slack => "slack",
            Self::Discord => "discord",
        }
    }
}

impl std::fmt::Display for WebhookFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for WebhookFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "generic" => Ok(Self::Generic),
            "slack" => Ok(Self::Slack),
            "discord" => Ok(Self::Discord),
            other => Err(format!(
                "unknown webhook format '{other}' (expected generic, slack, or discord)"
            )),
        }
    }
}

#[cfg(test)]
mod observability_tests {
    use super::*;

    #[test]
    fn webhook_requests_redact_secret_in_debug() {
        let create = CreateWebhookRequest {
            name: "Ops".into(),
            url: "https://hooks.example.com/123".into(),
            format: WebhookFormat::Slack,
            secret: Some("super-secret-hmac-key".into()),
            events: vec![WebhookEventKind::NodeOffline, WebhookEventKind::JobFailed],
            enabled: true,
        };
        let rendered = format!("{create:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("super-secret-hmac-key"));

        let update = UpdateWebhookRequest {
            secret: Some("another-secret-key".into()),
            ..UpdateWebhookRequest::default()
        };
        let rendered_upd = format!("{update:?}");
        assert!(rendered_upd.contains("[REDACTED]"));
        assert!(!rendered_upd.contains("another-secret-key"));
    }

    #[test]
    fn webhook_enums_roundtrip_str_and_json() {
        for &kind in WebhookEventKind::ALL {
            let s = kind.to_string();
            assert_eq!(s.parse::<WebhookEventKind>().unwrap(), kind);
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(
                serde_json::from_str::<WebhookEventKind>(&json).unwrap(),
                kind
            );
        }
        for fmt in [
            WebhookFormat::Generic,
            WebhookFormat::Slack,
            WebhookFormat::Discord,
        ] {
            let s = fmt.to_string();
            assert_eq!(s.parse::<WebhookFormat>().unwrap(), fmt);
            let json = serde_json::to_string(&fmt).unwrap();
            assert_eq!(serde_json::from_str::<WebhookFormat>(&json).unwrap(), fmt);
        }
    }

    #[test]
    fn observability_dtos_omit_none_optional_fields() {
        let stats = MachineStats {
            cpu_pct: 12.5,
            memory_used_mib: Some(2048),
            memory_total_mib: 4096,
            disk_used_bytes: None,
        };
        let val = serde_json::to_value(&stats).unwrap();
        assert!(val.get("disk_used_bytes").is_none());

        let legacy: MachineStats = serde_json::from_str(
            r#"{"cpu_pct": 12.5, "memory_used_mib": 2048, "memory_total_mib": 4096}"#,
        )
        .unwrap();
        assert_eq!(legacy, stats);

        let health = SystemHealthReport {
            status: ComponentStatus::Ok,
            version: "0.1.0".into(),
            uptime_secs: 42,
            components: vec![ComponentHealth {
                name: "database".into(),
                status: ComponentStatus::Ok,
                latency_ms: Some(1),
                detail: None,
            }],
            checked_at: OffsetDateTime::UNIX_EPOCH,
        };
        let health_val = serde_json::to_value(&health).unwrap();
        assert!(health_val["components"][0].get("detail").is_none());
        assert_eq!(
            serde_json::from_value::<SystemHealthReport>(health_val).unwrap(),
            health
        );
    }

    #[test]
    fn rbac_role_helpers_and_enum_roundtrips() {
        assert!(Role::Admin.is_admin());
        assert!(Role::Admin.is_operator_or_admin());
        assert!(Role::Admin.can_manage_infra());
        assert!(Role::Admin.can_write_machines());
        assert!(!Role::Admin.is_viewer());

        assert!(!Role::Operator.is_admin());
        assert!(Role::Operator.is_operator_or_admin());
        assert!(Role::Operator.can_manage_infra());
        assert!(Role::Operator.can_write_machines());
        assert!(!Role::Operator.is_viewer());

        assert!(!Role::Member.is_admin());
        assert!(!Role::Member.is_operator_or_admin());
        assert!(!Role::Member.can_manage_infra());
        assert!(Role::Member.can_write_machines());
        assert!(!Role::Member.is_viewer());

        assert!(!Role::Viewer.is_admin());
        assert!(!Role::Viewer.is_operator_or_admin());
        assert!(!Role::Viewer.can_manage_infra());
        assert!(!Role::Viewer.can_write_machines());
        assert!(Role::Viewer.is_viewer());

        for &role in Role::ALL {
            let s = role.to_string();
            assert_eq!(s.parse::<Role>().unwrap(), role);
            let json = serde_json::to_string(&role).unwrap();
            assert_eq!(serde_json::from_str::<Role>(&json).unwrap(), role);
        }

        for vis in [
            MachineVisibility::Private,
            MachineVisibility::Group,
            MachineVisibility::Everyone,
        ] {
            assert_eq!(vis.to_string().parse::<MachineVisibility>().unwrap(), vis);
            let json = serde_json::to_string(&vis).unwrap();
            assert_eq!(
                serde_json::from_str::<MachineVisibility>(&json).unwrap(),
                vis
            );
        }

        for access in [MachineShareAccess::View, MachineShareAccess::Control] {
            assert_eq!(
                access.to_string().parse::<MachineShareAccess>().unwrap(),
                access
            );
        }

        for grole in [GroupRole::Manager, GroupRole::Member] {
            assert_eq!(grole.to_string().parse::<GroupRole>().unwrap(), grole);
        }

        for backend in [
            crate::StorageBackendKind::LocalFs,
            crate::StorageBackendKind::ObjectStore,
        ] {
            assert_eq!(
                backend
                    .to_string()
                    .parse::<crate::StorageBackendKind>()
                    .unwrap(),
                backend
            );
        }

        for scope in [crate::ResourceScope::Global, crate::ResourceScope::User] {
            assert_eq!(
                scope.to_string().parse::<crate::ResourceScope>().unwrap(),
                scope
            );
        }

        for rvis in [
            crate::ResourceVisibility::Private,
            crate::ResourceVisibility::Scoped,
            crate::ResourceVisibility::Everyone,
        ] {
            assert_eq!(
                rvis.to_string()
                    .parse::<crate::ResourceVisibility>()
                    .unwrap(),
                rvis
            );
        }
    }

    #[test]
    fn groups_and_scoping_dtos_omit_none_optional_fields() {
        let group = Group {
            id: Uuid::nil(),
            slug: "qa".into(),
            name: "QA".into(),
            description: String::new(),
            quota: None,
            member_count: 1,
            machine_count: 0,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        };
        let group_val = serde_json::to_value(&group).unwrap();
        assert!(group_val.get("quota").is_none());
        assert_eq!(serde_json::from_value::<Group>(group_val).unwrap(), group);

        let quota = GroupQuota {
            max_vcpus: Some(8),
            max_memory_mib: None,
            max_disk_gib: None,
            max_running: Some(2),
        };
        let quota_val = serde_json::to_value(&quota).unwrap();
        assert!(quota_val.get("max_memory_mib").is_none());
        assert!(quota_val.get("max_disk_gib").is_none());

        let mv: MoveMachineRequest = serde_json::from_str(r#"{"target_node_id":"kvm-2"}"#).unwrap();
        assert_eq!(mv.keep_running, None);
        assert_eq!(mv.force_break_isolated, None);
    }
}
