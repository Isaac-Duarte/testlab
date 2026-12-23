//! Remote compute node status and capacity contracts (e.g. Apple Silicon Mac Tart nodes).
//!
//! Remote nodes connect outbound to `labd` over WebSocket and periodically report their
//! hardware capacity, running VM slot counts, and cached OCI images. `labd` exposes these
//! records via `GET /api/nodes` and embeds them in [`crate::HostCapacity::nodes`].

use std::fmt;

use time::OffsetDateTime;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::{ApiError, Job, OsFamily, ProviderKind};

/// Default maximum concurrent worker node updates during a fleet rollout.
const fn default_max_concurrent() -> u32 {
    1
}

/// Default worker drain timeout in seconds (15 minutes).
const fn default_drain_timeout_secs() -> u32 {
    900
}

/// Default UTC maintenance window duration in hours.
const fn default_maintenance_duration_hours() -> u8 {
    4
}

/// Apple Silicon Virtualization.framework hard cap on concurrent running macOS VMs.
pub const MAX_MACOS_CONCURRENT_VMS: u32 = 2;

api_type! {
    /// Connectivity state of a configured remote compute node.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeStatus {
        /// Connected over WebSocket and passing heartbeat liveness checks.
        Online,
        /// Disconnected or timed out; existing machines are preserved until it reconnects.
        Offline,
    }

    /// Feature capabilities probed dynamically by a worker node and reported in `Hello`/`Heartbeat`.
    #[derive(Eq, Default)]
    pub struct NodeCapabilities {
        /// Node can take internal/live snapshots of running VMs.
        #[serde(default)]
        pub live_snapshots: bool,
        /// Node supports VM hibernation (`managedSave` / suspend-to-disk).
        #[serde(default)]
        pub hibernate: bool,
        /// Node supports injecting keyboard scancodes (`Provider::send_key`).
        #[serde(default)]
        pub send_key: bool,
        /// Node supports injecting pointer/mouse events (`Provider::send_mouse`).
        #[serde(default)]
        pub send_mouse: bool,
        /// Node supports disconnecting a VM NIC (`NetworkMode::Offline`).
        #[serde(default)]
        pub net_offline: bool,
        /// Node supports L2-isolated VM groups (`NetworkMode::Isolated`).
        #[serde(default)]
        pub net_isolated: bool,
        /// Node can shape VM traffic with Linux `tc` (probed via `/proc/self/status` `CAP_NET_ADMIN`).
        #[serde(default)]
        pub net_slow_tc: bool,
        /// Node supports flattening a VM disk into a standalone base image (`MakeImage`).
        #[serde(default)]
        pub flatten_disk: bool,
        /// Node supports exporting and importing VM archives.
        #[serde(default)]
        pub archive_export: bool,
        /// Node reports live per-domain CPU and memory statistics (`Provider::domain_stats`).
        #[serde(default)]
        pub domain_stats: bool,
        /// Node supports attaching and ejecting virtual optical media (CD-ROM ISO images).
        #[serde(default)]
        pub cdrom_media: bool,
        /// Node supports controller-orchestrated remote binary updates (`StageUpdate`/`ApplyUpdate`).
        #[serde(default)]
        pub remote_update: bool,
        /// Node supports virtual IPMI thermal sensors (`ThermalProvider`).
        #[serde(default)]
        pub thermal_sensors: bool,
        /// Node supports virtual ACPI battery and AC adapter emulation (`BatteryProvider`).
        #[serde(default)]
        pub battery_emulation: bool,
        /// Node supports physical USB Wi-Fi adapter passthrough (`WifiProvider`).
        #[serde(default)]
        pub wifi_passthrough: bool,
    }

    /// Live hardware capacity, performance telemetry, and VM slot usage reported by a remote compute node.
    #[derive(Default)]
    pub struct NodeCapacity {
        /// Hostname reported by the remote node, e.g. `"macbook-pro.local"`.
        pub hostname: String,
        /// Total physical RAM in MiB.
        pub memory_total_mib: u64,
        /// Available RAM in MiB (`free + inactive + speculative` on macOS).
        pub memory_available_mib: u64,
        /// RAM held back for the remote node's own OS and non-lab workloads, in MiB.
        pub memory_reserved_mib: u64,
        /// Total capacity of the filesystem holding VM images, in GiB.
        pub disk_total_gib: u64,
        /// Free space on the filesystem holding VM images, in GiB.
        pub disk_free_gib: u64,
        /// Logical CPU count on the remote node.
        pub cpu_threads: u32,
        /// Effective maximum concurrent VMs allowed on this node (at most 2 for macOS on Apple Silicon).
        pub max_vms: u32,
        /// Number of currently running VMs observed on this node.
        pub running_vms: u32,
        /// Base OCI images currently cached locally on the node (e.g. `"ghcr.io/cirruslabs/macos-tahoe-base:latest"`).
        #[serde(default)]
        pub cached_images: Vec<String>,
        /// Host CPU utilization (`0.0..=100.0`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub cpu_usage_pct: Option<f32>,
        /// 1-minute host load average.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub load_avg_1m: Option<f32>,
        /// 5-minute host load average.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub load_avg_5m: Option<f32>,
        /// 15-minute host load average.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub load_avg_15m: Option<f32>,
        /// Total host swap space in MiB.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub swap_total_mib: Option<u64>,
        /// Used host swap space in MiB.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub swap_used_mib: Option<u64>,
        /// Host I/O pressure percentage (Linux PSI `avg10` or macOS equivalent).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub io_pressure_pct: Option<f32>,
        /// Host memory pressure percentage (Linux PSI `avg10` or macOS memory pressure).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub mem_pressure_pct: Option<f32>,
        /// Aggregate host disk read throughput in bytes per second.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub disk_read_bytes_per_sec: Option<u64>,
        /// Aggregate host disk write throughput in bytes per second.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub disk_write_bytes_per_sec: Option<u64>,
        /// Aggregate host network receive throughput in bytes per second.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub net_rx_bytes_per_sec: Option<u64>,
        /// Aggregate host network transmit throughput in bytes per second.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub net_tx_bytes_per_sec: Option<u64>,
        /// Total bytes used by the worker's local artifact cache.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub cache_used_bytes: Option<u64>,
        /// Physical USB Wi-Fi adapters currently discovered on this compute node.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<crate::HostWifiAdapter>>", optional)]
        pub wifi_adapters: Vec<crate::HostWifiAdapter>,
    }

    /// Live WebSocket transport health metrics for a compute node session.
    #[derive(Eq, Default)]
    pub struct NodeTransportStats {
        /// Latest WebSocket ping/pong round-trip latency in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub ws_rtt_ms: Option<u64>,
        /// UTC timestamp when the current WebSocket session connected.
        #[ts(type = "string", optional)]
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "time::serde::rfc3339::option"
        )]
        pub connected_since: Option<OffsetDateTime>,
        /// Number of times this node has reconnected since `labd` started.
        #[serde(default)]
        pub reconnect_count: u64,
        /// Number of currently active multiplexed binary streams on this node session.
        #[serde(default)]
        pub active_streams: u32,
    }

    /// Public view of a compute node (`GET /api/nodes`, `GET /api/nodes/{id}`, and
    /// [`crate::HostCapacity::nodes`]).
    pub struct NodeInfo {
        /// Configured identifier of the node, e.g. `"kvm-main"`, `"mbp-m4"`.
        pub id: String,
        /// Human-friendly display name, e.g. `"MacBook Pro"`.
        pub name: String,
        /// Backend provider driven through this node (`libvirt` or `tart`).
        pub provider: ProviderKind,
        /// CPU architecture reported by the node (e.g. `"x86_64"`, `"aarch64"`).
        #[serde(default)]
        pub arch: String,
        /// OS families this node can schedule (e.g. `["windows", "linux"]` or `["mac_os"]`).
        #[serde(default)]
        pub supported_os: Vec<OsFamily>,
        /// Current online/offline connectivity state.
        pub status: NodeStatus,
        /// When `true`, blocks new machine placements, golden builds, and archive restores.
        #[serde(default)]
        pub draining: bool,
        /// When `false`, excludes this node from automatic scheduling and explicit placements.
        #[serde(default = "crate::default_true")]
        pub schedulable: bool,
        /// Configured minimum RAM reserve (MiB) left free on this node.
        #[serde(default)]
        pub memory_reserve_mib: u64,
        /// Optional maximum concurrent VM slot limit (`None` = unlimited).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_vms: Option<u32>,
        /// Optional placement labels configured on this node.
        #[serde(default)]
        pub labels: Vec<String>,
        /// Dynamically probed feature capabilities reported by the worker.
        #[serde(default)]
        pub capabilities: NodeCapabilities,
        /// Remote node daemon version reported in its handshake, if ever connected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub version: Option<String>,
        /// Semver & protocol compatibility status relative to `labd`.
        #[serde(default)]
        pub version_status: NodeVersionStatus,
        /// Last time `labd` received a handshake, heartbeat, or frame from this node (UTC).
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub last_seen_at: Option<OffsetDateTime>,
        /// Latest hardware capacity snapshot reported by the node (omitted while never connected).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub capacity: Option<NodeCapacity>,
        /// Live WebSocket transport health metrics (omitted when unavailable).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub transport: Option<NodeTransportStats>,
        /// Per-node update policy override (`inherit`, `auto`, `manual`, or `pinned`).
        #[serde(default)]
        pub update_policy: NodeUpdateOverride,
        /// Rust release target triple reported by the worker (e.g. `"x86_64-unknown-linux-gnu"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub target_triple: Option<String>,
        /// Optional human-readable reason explaining why this node is pinned to its current version.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub update_hold_reason: Option<String>,
        /// Current state of an active or most recent update operation on this node.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub update_state: Option<NodeUpdateState>,
        /// Target semver version of an active update operation on this node.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub target_version: Option<String>,
        /// Active `update_node` job identifier targeting this node, if an update is in progress.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub active_update_job_id: Option<Uuid>,
        /// UTC timestamp when the last update on this node completed.
        #[ts(type = "string", optional)]
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "time::serde::rfc3339::option"
        )]
        pub last_update_at: Option<OffsetDateTime>,
        /// Last failed or rolled-back update error recorded for this node, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub last_update_error: Option<ApiError>,
    }

    /// One timestamped telemetry sample for a compute node (`GET /api/nodes/{id}/metrics`).
    pub struct NodeMetricsPoint {
        /// Sample capture timestamp (UTC).
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub ts: OffsetDateTime,
        /// Host CPU utilization (`0.0..=100.0`), when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub cpu_usage_pct: Option<f32>,
        /// 1-minute host load average, when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub load_avg_1m: Option<f32>,
        /// Used physical RAM in MiB.
        pub memory_used_mib: u64,
        /// Total physical RAM in MiB.
        pub memory_total_mib: u64,
        /// Used filesystem space in GiB.
        pub disk_used_gib: u64,
        /// Total filesystem space in GiB.
        pub disk_total_gib: u64,
        /// Aggregate host disk read throughput in bytes per second, when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub disk_read_bytes_per_sec: Option<u64>,
        /// Aggregate host disk write throughput in bytes per second, when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub disk_write_bytes_per_sec: Option<u64>,
        /// Aggregate host network receive throughput in bytes per second, when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub net_rx_bytes_per_sec: Option<u64>,
        /// Aggregate host network transmit throughput in bytes per second, when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub net_tx_bytes_per_sec: Option<u64>,
        /// Number of running VMs observed on this node at `ts`.
        pub running_vms: u32,
        /// WebSocket ping/pong round-trip latency in milliseconds, when measured.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub ws_rtt_ms: Option<u64>,
    }

    /// Recent telemetry history for a compute node (`GET /api/nodes/{id}/metrics`).
    pub struct NodeMetricsHistory {
        /// Compute node identifier.
        pub node_id: String,
        /// Chronologically ordered telemetry samples (oldest first).
        pub points: Vec<NodeMetricsPoint>,
    }

    /// Outcome severity of a single remote worker doctor check.
    #[derive(Copy, Eq, Hash, PartialOrd, Ord)]
    #[serde(rename_all = "lowercase")]
    pub enum DoctorCheckStatus {
        Pass,
        Warn,
        Fail,
    }

    /// One diagnostic check result reported by a remote compute node (`POST /api/nodes/{id}/doctor`).
    #[derive(Eq)]
    pub struct DoctorCheck {
        /// Stable machine-readable check identifier (e.g. `"kvm"`, `"libvirt"`).
        pub id: String,
        /// Short human-readable title.
        pub title: String,
        /// Check outcome (`pass`, `warn`, or `fail`).
        pub status: DoctorCheckStatus,
        /// Plain-English summary of what was observed.
        pub detail: String,
        /// Actionable remediation step for `warn` / `fail` checks (omitted on `pass`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub fix: Option<String>,
    }

    /// Response of `POST /api/nodes/{id}/doctor` and `NodeRpcOp::Doctor`.
    #[derive(Eq)]
    pub struct NodeDoctorResponse {
        /// Compute node identifier (populated by `labd` when returning over HTTP).
        #[serde(default)]
        pub node_id: String,
        /// Individual diagnostic check outcomes reported by the worker.
        pub checks: Vec<DoctorCheck>,
        /// One-line summary of the diagnostic run.
        pub summary: String,
        /// Diagnostic exit code (`0` = all passed, `1` = warnings, `2` = failures).
        pub exit_code: i32,
        /// UTC timestamp when the diagnostics completed.
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub checked_at: OffsetDateTime,
    }

    /// `POST /api/nodes/{id}/cache/evict`: evict cached artifacts from a remote worker node.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct EvictCacheRequest {
        /// Specific lowercase hex SHA-256 digests to evict.
        #[serde(default)]
        pub sha256s: Vec<String>,
        /// When `true`, evict all cached artifacts not currently locked or referenced by a VM backing chain.
        #[serde(default)]
        pub all_unused: bool,
    }

    /// Response of `POST /api/nodes/{id}/cache/evict` and `NodeRpcOp::EvictCache`.
    #[derive(Default, Eq)]
    pub struct EvictCacheResponse {
        /// Lowercase hex SHA-256 digests evicted from the worker cache.
        #[serde(default)]
        pub evicted: Vec<String>,
        /// Digests skipped because they are locked or still referenced by a VM backing chain.
        #[serde(default)]
        pub skipped_in_use: Vec<String>,
        /// Total disk space reclaimed on the worker node, in bytes.
        #[serde(default)]
        pub freed_bytes: u64,
    }

    /// Semver and protocol compatibility status of a worker node relative to `labd`.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeVersionStatus {
        /// Worker version matches or is compatible with the current controller release.
        #[default]
        UpToDate,
        /// Worker protocol is compatible, but a newer `lab-node` release is available.
        UpdateAvailable,
        /// Worker protocol or version is incompatible and must be upgraded before scheduling.
        Incompatible,
    }

    /// `POST /api/node/join`: one-time enrollment request sent by `lab-node join`.
    #[serde(deny_unknown_fields)]
    pub struct NodeJoinRequest {
        /// Optional human-friendly display name (defaults to join token's `suggested_name` or hostname).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        /// Worker host's reported hostname.
        pub hostname: String,
        /// Compute backend hosted by this worker (`libvirt` or `tart`).
        pub provider: ProviderKind,
        /// CPU architecture string (e.g. `"x86_64"` or `"aarch64"`).
        pub arch: String,
        /// Worker daemon semver version string.
        pub node_version: String,
        /// Dynamically probed worker feature capabilities.
        #[serde(default)]
        pub capabilities: NodeCapabilities,
        /// Optional worker-local RAM reserve in MiB.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub memory_reserve_mib: Option<u64>,
        /// Optional maximum concurrent VM slot limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_vms: Option<u32>,
        /// Optional placement labels advertised by this worker.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub labels: Vec<String>,
    }
}

api_type_no_debug! {
    /// Response of `POST /api/node/join` with the newly minted persistent node credential.
    #[derive(Eq)]
    pub struct NodeJoinResponse {
        /// Assigned node slug identifier (e.g. `"kvm-main"`).
        pub node_id: String,
        /// Persistent bearer token (`labnode_<8hex>_<secret>`), shown once.
        pub node_token: String,
        /// Outbound WebSocket URL for the worker control channel (e.g. `wss://.../api/node/ws`).
        pub ws_url: String,
        /// Required node wire protocol version.
        pub protocol_version: u32,
    }
}

impl fmt::Debug for NodeJoinResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeJoinResponse")
            .field("node_id", &self.node_id)
            .field("node_token", &"[REDACTED]")
            .field("ws_url", &self.ws_url)
            .field("protocol_version", &self.protocol_version)
            .finish()
    }
}

api_type! {
    /// `POST /api/nodes/join-tokens` (admin human session only): mint a single-use node enrollment token.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct CreateJoinTokenRequest {
        /// Optional suggested node name applied if the joining worker does not override it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub suggested_name: Option<String>,
        /// Optional provider restriction (`libvirt` or `tart`) enforced at join time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub expected_provider: Option<ProviderKind>,
        /// Token lifetime in minutes (default 15).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub ttl_minutes: Option<u32>,
    }

    /// Metadata for a single-use node join token (`GET /api/nodes/join-tokens`).
    #[derive(Eq)]
    pub struct NodeJoinTokenInfo {
        pub id: Uuid,
        /// Non-secret lookup prefix (`labjoin_<8hex>`).
        pub token_prefix: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub suggested_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub expected_provider: Option<ProviderKind>,
        pub created_by: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub created_by_login: Option<String>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub expires_at: OffsetDateTime,
        #[ts(type = "string | null")]
        #[serde(default, with = "time::serde::rfc3339::option")]
        pub used_at: Option<OffsetDateTime>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub used_by_node_id: Option<String>,
    }
}

api_type_no_debug! {
    /// 201 response of `POST /api/nodes/join-tokens`: metadata plus the one-time plaintext secret.
    #[derive(Eq)]
    pub struct CreateJoinTokenResponse {
        pub token: NodeJoinTokenInfo,
        /// Plaintext join token (`labjoin_<8hex>_<secret>`), shown once.
        pub secret: String,
    }
}

impl fmt::Debug for CreateJoinTokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateJoinTokenResponse")
            .field("token", &self.token)
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

api_type! {
    /// `PATCH /api/nodes/{id}` (admin human session only); omitted fields are unchanged.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct UpdateNodeRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub draining: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub schedulable: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub memory_reserve_mib: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_vms: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub labels: Option<Vec<String>>,
        /// Per-node update policy override (`inherit`, `auto`, `manual`, or `pinned`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub update_policy: Option<NodeUpdateOverride>,
        /// Optional hold reason shown when `update_policy` is `pinned` (empty string clears it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub update_hold_reason: Option<String>,
    }

    /// Canonical lifecycle state of a single worker node update operation.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeUpdateState {
        /// Update has been queued and is waiting for a rollout slot or execution.
        Queued,
        /// Worker is downloading and cryptographically verifying the target binary.
        Staging,
        /// Controller is draining workloads and active streams from the node.
        Draining,
        /// Controller enabled the transient quiesce gate to confirm zero in-flight RPCs/streams.
        Quiescing,
        /// Worker acknowledged `ApplyUpdate` and is swapping the binary and restarting.
        Applying,
        /// Waiting for the restarted worker process to reconnect with the new version.
        Restarting,
        /// Running Level 2 controller health checks (`Doctor`, VM list reconciliation, stability hold).
        Verifying,
        /// Update succeeded, was confirmed, and scheduling was restored.
        Succeeded,
        /// Update failed verification or crashed on boot and was rolled back to the previous binary.
        RolledBack,
        /// Update failed before or during verification.
        Failed,
        /// Update was cancelled before reaching the `applying` point of no return.
        Cancelled,
    }

    /// Provider-aware workload draining strategy used before restarting a worker node for update.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeUpdateDrainMode {
        /// Automatically select `quiesce` on Linux KVM and `wait_idle` on macOS Tart.
        #[default]
        Auto,
        /// Wait for zero active jobs and zero active streams (KVM only; VMs stay running).
        Quiesce,
        /// Wait for zero running VMs, zero active jobs, and zero active streams.
        WaitIdle,
        /// Hibernate running managed VMs before restarting and automatically resume them afterward.
        HibernateVms,
        /// Gracefully stop running managed VMs before restarting.
        StopVms,
    }

    /// Global fleet automatic update mode (`GET`/`PATCH /api/nodes/update-policy`).
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeUpdatePolicyMode {
        /// Only update nodes when explicitly triggered by an admin (safe default).
        #[default]
        Manual,
        /// Automatically roll out compatible updates to eligible nodes.
        Auto,
    }

    /// Per-node override of the global fleet update policy (`nodes.update_policy`).
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeUpdateOverride {
        /// Follow the global fleet update policy.
        #[default]
        Inherit,
        /// Automatically update this node when a newer compatible release is available.
        Auto,
        /// Require an explicit manual trigger for this node even when global policy is `auto`.
        Manual,
        /// Pin this node to its current version; skipped by auto updates and fleet rollouts.
        Pinned,
    }

    /// Optional recurring UTC maintenance window gating automatic worker node rollouts.
    #[derive(Eq)]
    pub struct NodeUpdateMaintenanceWindow {
        /// When `true`, automatic rollouts only start inside this UTC schedule.
        #[serde(default)]
        pub enabled: bool,
        /// Allowed UTC weekdays (`0` = Sunday .. `6` = Saturday; empty = every day).
        #[serde(default)]
        pub days: Vec<u8>,
        /// Window start hour in UTC (`0..=23`).
        #[serde(default)]
        pub start_hour_utc: u8,
        /// Window duration in hours (`1..=24`).
        #[serde(default = "default_maintenance_duration_hours")]
        pub duration_hours: u8,
    }

    /// Global fleet worker node update policy stored in controller settings.
    #[derive(Eq)]
    pub struct NodeUpdatePolicy {
        /// Global update mode (`manual` default or `auto`).
        #[serde(default)]
        pub mode: NodeUpdatePolicyMode,
        /// Default provider-aware drain mode (`auto` default).
        #[serde(default)]
        pub drain_mode: NodeUpdateDrainMode,
        /// Optional UTC maintenance window gating automatic rollouts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub maintenance_window: Option<NodeUpdateMaintenanceWindow>,
        /// Maximum number of nodes updated concurrently during a rollout (`1..=10`, default `1`).
        #[serde(default = "default_max_concurrent")]
        pub max_concurrent: u32,
        /// When `true`, pause any active fleet rollout immediately if a node fails or rolls back.
        #[serde(default = "crate::default_true")]
        pub pause_on_failure: bool,
        /// When `true`, cordon nodes during update and restore their prior `draining` state afterward.
        #[serde(default = "crate::default_true")]
        pub auto_cordon: bool,
        /// Maximum seconds to wait for workloads/streams to drain before aborting (`default 900`).
        #[serde(default = "default_drain_timeout_secs")]
        pub drain_timeout_secs: u32,
    }

    /// `PATCH /api/nodes/update-policy` (admin human session only); omitted fields are unchanged.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct UpdateNodeUpdatePolicyRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub mode: Option<NodeUpdatePolicyMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub drain_mode: Option<NodeUpdateDrainMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub maintenance_window: Option<NodeUpdateMaintenanceWindow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_concurrent: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub pause_on_failure: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub auto_cordon: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub drain_timeout_secs: Option<u32>,
    }

    /// Lifecycle state of a multi-node fleet update rollout.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeRolloutState {
        Running,
        Paused,
        Completed,
        Cancelled,
    }

    /// Source that initiated a fleet update rollout.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeRolloutTrigger {
        Manual,
        Auto,
    }

    /// Source that initiated an individual worker node update record.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum NodeUpdateTrigger {
        Manual,
        Auto,
        Rollout,
    }

    /// Status snapshot of an active or historical fleet worker rollout (`Event::NodeRollout` and
    /// `GET /api/nodes/update-policy`).
    pub struct NodeRolloutStatus {
        pub id: Uuid,
        pub state: NodeRolloutState,
        pub trigger: NodeRolloutTrigger,
        pub target_version: String,
        pub drain_mode: NodeUpdateDrainMode,
        pub max_concurrent: u32,
        pub pause_on_failure: bool,
        /// Ordered list of target node identifiers included in this rollout.
        pub node_ids: Vec<String>,
        /// Nodes that completed their update successfully.
        #[serde(default)]
        pub completed_node_ids: Vec<String>,
        /// Nodes skipped (e.g. pinned, already up to date, or ineligible).
        #[serde(default)]
        pub skipped_node_ids: Vec<String>,
        /// Node whose failure paused or halted the rollout, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub failed_node_id: Option<String>,
        /// Machine-readable or operator-facing reason the rollout is paused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub pause_reason: Option<String>,
        /// Error that paused or failed the rollout, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub last_error: Option<ApiError>,
        /// Admin user who initiated this rollout (`None` for automatic policy rollouts).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub created_by: Option<Uuid>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub created_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
        #[ts(type = "string", optional)]
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "time::serde::rfc3339::option"
        )]
        pub finished_at: Option<OffsetDateTime>,
    }

    /// Historical or in-progress record of a single worker node update (`node_updates`).
    pub struct NodeUpdateRecord {
        pub id: Uuid,
        pub node_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub rollout_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub job_id: Option<Uuid>,
        pub trigger: NodeUpdateTrigger,
        pub state: NodeUpdateState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub from_version: Option<String>,
        pub to_version: String,
        pub drain_mode: NodeUpdateDrainMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub error: Option<ApiError>,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub started_at: OffsetDateTime,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub updated_at: OffsetDateTime,
        #[ts(type = "string", optional)]
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "time::serde::rfc3339::option"
        )]
        pub finished_at: Option<OffsetDateTime>,
    }

    /// Metadata for a signed `lab-node` release binary hosted on the controller (`labd`).
    #[derive(Eq)]
    pub struct NodeReleaseAsset {
        /// Semantic version string (without leading `v`, e.g. `"0.4.0"`).
        pub version: String,
        /// Rust release target triple (e.g. `"x86_64-unknown-linux-gnu"`, `"aarch64-apple-darwin"`).
        pub target_triple: String,
        /// Asset filename (e.g. `"lab-node-v0.4.0-x86_64-unknown-linux-gnu"`).
        pub filename: String,
        /// Lowercase hex SHA-256 digest of the hosted binary.
        pub sha256: String,
        /// Exact file size of the hosted binary in bytes.
        pub size_bytes: u64,
        /// UTC timestamp when this release binary was uploaded/staged on the controller.
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub uploaded_at: OffsetDateTime,
    }

    /// Response of `GET /api/nodes/update-policy`: controller version, global update policy,
    /// active/paused fleet rollout, recent per-node update history, and controller-hosted binaries.
    pub struct NodeUpdateOverview {
        pub controller_version: String,
        pub policy: NodeUpdatePolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub rollout: Option<NodeRolloutStatus>,
        #[serde(default)]
        pub recent_updates: Vec<NodeUpdateRecord>,
        /// Signed `lab-node` release binaries hosted directly by the controller.
        #[serde(default)]
        pub hosted_releases: Vec<NodeReleaseAsset>,
    }

    /// `POST /api/nodes/{id}/update` (admin human session only): trigger a single-node update.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct TriggerNodeUpdateRequest {
        /// Optional compatible target semver version override (defaults to controller version).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub target_version: Option<String>,
        /// Optional drain mode override (defaults to global policy `drain_mode`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub drain_mode: Option<NodeUpdateDrainMode>,
        /// Must be `true` to update a node whose `update_policy` is `pinned`.
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub force_pinned: bool,
        /// When `true`, proceed without waiting for interactive browser console streams to close.
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub force_disconnect_consoles: bool,
        /// When `true`, instruct the worker to clear `target_version` from its local `failed_versions` blocklist.
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub retry_failed: bool,
    }

    /// `POST /api/nodes/updates/rollout` (admin human session only): start a rolling fleet update.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct StartNodeRolloutRequest {
        /// Optional explicit subset of node IDs to update (omit to target all eligible outdated nodes).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub node_ids: Option<Vec<String>>,
        /// Optional compatible target semver version override (defaults to controller version).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub target_version: Option<String>,
        /// Optional drain mode override (defaults to global policy `drain_mode`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub drain_mode: Option<NodeUpdateDrainMode>,
    }

    /// `POST /api/nodes/{id}/cache/warm` (admin human session only): pre-pull a golden image onto a node.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WarmCacheRequest {
        pub image_id: Uuid,
    }

    /// Response of `POST /api/nodes/{id}/cache/warm`.
    #[derive(Eq)]
    pub struct WarmCacheResponse {
        pub node_id: String,
        pub image_id: Uuid,
        pub status: String,
    }

    /// Query parameters for `DELETE /api/nodes/{id}`.
    #[derive(Default, Eq, IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct DeleteNodeQuery {
        /// Force removal even if machines still reference this node (deletes those machine rows first).
        #[serde(default)]
        pub force: bool,
    }

    /// Action to apply to running VMs on a node via `POST /api/nodes/{id}/drain-vms`.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum DrainNodeVmsAction {
        /// Shut down running VMs on the node.
        #[default]
        Stop,
        /// Hibernate running VMs on the node.
        Hibernate,
    }

    /// `POST /api/nodes/{id}/drain-vms` (admin human session only): stop or hibernate all running VMs on a node.
    #[derive(Default, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct DrainNodeVmsRequest {
        /// Action to perform (`stop` or `hibernate`, default `stop`).
        #[serde(default)]
        pub action: DrainNodeVmsAction,
        /// When `action == stop`, force power off instead of graceful guest shutdown.
        #[serde(default)]
        pub force: bool,
    }

    /// Response of `POST /api/nodes/{id}/drain-vms`.
    pub struct DrainNodeVmsResponse {
        pub node_id: String,
        pub action: DrainNodeVmsAction,
        pub jobs: Vec<Job>,
        #[serde(default)]
        pub skipped_machine_ids: Vec<Uuid>,
    }

    /// Logical content-addressed or OCI image reference replacing raw controller host paths.
    #[derive(Eq)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum ImageRef {
        /// Content-addressed golden disk or ISO managed by `labd`'s artifact store.
        Artifact {
            image_id: Uuid,
            sha256: String,
            size_bytes: u64,
            format: String,
        },
        /// OCI VM image reference (e.g. macOS Tart base image).
        Oci { reference: String },
    }

    /// Transfer mode selected by `labd` for a resumable artifact upload session.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum UploadMode {
        /// Direct-to-object-storage presigned multipart `PUT`s (e.g. Cloudflare R2).
        PresignedMultipart,
        /// Controller-proxied `LocalFS` resumable chunked `PATCH` uploads.
        Chunked,
    }

    /// Target artifact category for a resumable upload session.
    #[derive(Copy, Eq, Hash)]
    #[serde(rename_all = "snake_case")]
    pub enum UploadPurpose {
        /// Flattened golden base image (`goldens/sha256/<hex>.qcow2`).
        Golden,
        /// Self-contained machine archive bundle (`archives/<id>.tar`).
        Archive,
        /// Installer or driver ISO image (`library/sha256/<hex>.iso`).
        Iso,
        /// Software pack installer artifact (`packs/sha256/<hex>`).
        PackArtifact,
    }

    /// Request body for starting a resumable multipart/chunked upload session.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct StartUploadRequest {
        pub purpose: UploadPurpose,
        /// Scoped upload grant ID issued by `labd` for node-initiated uploads (`MakeImage`, archives).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub grant_id: Option<Uuid>,
        /// Target catalog entry ID for admin ISO uploads (`purpose == iso`). Omit to upload a
        /// custom ISO (providing `name` and `os` instead).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub catalog_id: Option<String>,
        /// Display name for a custom ISO upload (`purpose == iso`, `catalog_id` omitted; 1-64 chars).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        /// Optional description for a custom ISO upload (`purpose == iso`, `catalog_id` omitted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub description: Option<String>,
        /// Target software pack ID for pack artifact uploads (`purpose == pack_artifact`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub pack_id: Option<Uuid>,
        /// Optional pack profile ID for profile-scoped artifact overrides.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub profile_id: Option<Uuid>,
        /// Target OS family for pack artifact uploads.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub os: Option<OsFamily>,
        /// Original filename metadata (e.g. `"installer.msi"` or `"win11.iso"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub file_name: Option<String>,
        /// Exact total byte length of the artifact to upload.
        pub size_bytes: u64,
        /// Expected lowercase hex SHA-256 digest, when already computed before upload start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub sha256: Option<String>,
        /// Optional compute node placement labels required by machines using an uploaded custom ISO.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<String>>", optional)]
        pub required_node_labels: Vec<String>,
    }

    /// Response returned when a resumable upload session is created.
    #[derive(Eq)]
    pub struct StartUploadResponse {
        pub upload_id: Uuid,
        pub mode: UploadMode,
        /// Fixed uniform part/chunk size in bytes (64 MiB).
        pub part_size_bytes: u64,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub expires_at: OffsetDateTime,
    }

    /// `POST .../uploads/{upload_id}/parts`: request short-lived presigned `UploadPart` URLs.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct SignPartsRequest {
        /// 1-based multipart part numbers (`1..=10000`).
        pub part_numbers: Vec<u32>,
    }
}

api_type_no_debug! {
    /// One presigned multipart `UploadPart` URL returned by [`SignPartsResponse`].
    #[derive(Eq)]
    pub struct SignedPartUrl {
        pub part_number: u32,
        pub url: String,
        #[ts(type = "string")]
        #[serde(with = "time::serde::rfc3339")]
        pub expires_at: OffsetDateTime,
    }
}

impl fmt::Debug for SignedPartUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedPartUrl")
            .field("part_number", &self.part_number)
            .field("url", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

api_type! {
    /// Response of `POST .../uploads/{upload_id}/parts`.
    #[derive(Eq)]
    pub struct SignPartsResponse {
        pub parts: Vec<SignedPartUrl>,
    }

    /// One completed multipart upload part (`part_number` + response `ETag`).
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct CompletedPart {
        pub part_number: u32,
        pub etag: String,
    }

    /// `POST .../uploads/{upload_id}/complete`: finalize and promote a completed upload.
    #[derive(Eq)]
    #[serde(deny_unknown_fields)]
    pub struct CompleteUploadRequest {
        /// Full-object lowercase hex SHA-256 digest computed over the uploaded bytes.
        pub sha256: String,
        /// Ordered list of uploaded part `ETag` records (required for `presigned_multipart`; omitted for `chunked`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(as = "Option<Vec<CompletedPart>>", optional)]
        pub parts: Vec<CompletedPart>,
    }
}

/// Metadata returned by a worker after downloading and verifying a staged release binary
/// (`NodeRpcOp::StageUpdate`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StagedUpdateInfo {
    /// Verified target semver version string (without leading `v`).
    pub target_version: String,
    /// Rust release target triple matched by the staged binary.
    pub target_triple: String,
    /// Lowercase hex SHA-256 digest of the verified staged binary.
    pub sha256: String,
    /// `true` when the running binary is already at `target_version`.
    #[serde(default)]
    pub already_installed: bool,
}

/// Acknowledgement returned by a worker right before applying a staged update and restarting
/// (`NodeRpcOp::ApplyUpdate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ApplyUpdateAck {
    /// `true` when the worker has triggered the OS applier/watchdog and will restart immediately.
    pub will_restart: bool,
}

/// Update verification or autonomous rollback status reported by a worker in `Hello` after restart.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerUpdateBootReport {
    /// Worker booted the newly installed binary and is awaiting controller Level 2 verification.
    PendingVerification {
        update_id: Uuid,
        previous_version: String,
    },
    /// Worker or OS applier rolled back to the previous binary after a failed boot or verification.
    RolledBack {
        update_id: Uuid,
        attempted_version: String,
        reason: String,
    },
}

impl Default for NodeUpdateMaintenanceWindow {
    fn default() -> Self {
        Self {
            enabled: false,
            days: Vec::new(),
            start_hour_utc: 2,
            duration_hours: default_maintenance_duration_hours(),
        }
    }
}

impl Default for NodeUpdatePolicy {
    fn default() -> Self {
        Self {
            mode: NodeUpdatePolicyMode::Manual,
            drain_mode: NodeUpdateDrainMode::Auto,
            maintenance_window: None,
            max_concurrent: default_max_concurrent(),
            pause_on_failure: true,
            auto_cordon: true,
            drain_timeout_secs: default_drain_timeout_secs(),
        }
    }
}

impl NodeUpdateState {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Staging => "staging",
            Self::Draining => "draining",
            Self::Quiescing => "quiescing",
            Self::Applying => "applying",
            Self::Restarting => "restarting",
            Self::Verifying => "verifying",
            Self::Succeeded => "succeeded",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Returns `true` when this state represents an in-progress update.
    pub const fn is_active(self) -> bool {
        matches!(
            self,
            Self::Queued
                | Self::Staging
                | Self::Draining
                | Self::Quiescing
                | Self::Applying
                | Self::Restarting
                | Self::Verifying
        )
    }

    /// Returns `true` when this state is terminal (`succeeded`, `rolled_back`, `failed`, `cancelled`).
    pub const fn is_terminal(self) -> bool {
        !self.is_active()
    }

    /// Returns `true` when cancellation is still permitted (before `applying`).
    pub const fn is_cancellable(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Staging | Self::Draining | Self::Quiescing
        )
    }
}

impl fmt::Display for NodeUpdateState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for NodeUpdateState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "queued" => Ok(Self::Queued),
            "staging" => Ok(Self::Staging),
            "draining" => Ok(Self::Draining),
            "quiescing" => Ok(Self::Quiescing),
            "applying" => Ok(Self::Applying),
            "restarting" => Ok(Self::Restarting),
            "verifying" => Ok(Self::Verifying),
            "succeeded" => Ok(Self::Succeeded),
            "rolled_back" => Ok(Self::RolledBack),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(format!("unknown node update state '{other}'")),
        }
    }
}

impl NodeUpdateDrainMode {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Quiesce => "quiesce",
            Self::WaitIdle => "wait_idle",
            Self::HibernateVms => "hibernate_vms",
            Self::StopVms => "stop_vms",
        }
    }
}

impl fmt::Display for NodeUpdateDrainMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for NodeUpdateDrainMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "auto" => Ok(Self::Auto),
            "quiesce" => Ok(Self::Quiesce),
            "wait_idle" => Ok(Self::WaitIdle),
            "hibernate_vms" => Ok(Self::HibernateVms),
            "stop_vms" => Ok(Self::StopVms),
            other => Err(format!("unknown node update drain mode '{other}'")),
        }
    }
}

impl NodeUpdatePolicyMode {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }
}

impl fmt::Display for NodeUpdatePolicyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for NodeUpdatePolicyMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "manual" => Ok(Self::Manual),
            "auto" => Ok(Self::Auto),
            other => Err(format!("unknown node update policy mode '{other}'")),
        }
    }
}

impl NodeUpdateOverride {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Pinned => "pinned",
        }
    }
}

impl fmt::Display for NodeUpdateOverride {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for NodeUpdateOverride {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "inherit" => Ok(Self::Inherit),
            "auto" => Ok(Self::Auto),
            "manual" => Ok(Self::Manual),
            "pinned" => Ok(Self::Pinned),
            other => Err(format!("unknown node update override '{other}'")),
        }
    }
}

impl NodeRolloutState {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Returns `true` when this rollout is still active (`running` or `paused`).
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Paused)
    }
}

impl fmt::Display for NodeRolloutState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for NodeRolloutState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "completed" => Ok(Self::Completed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(format!("unknown node rollout state '{other}'")),
        }
    }
}

impl NodeRolloutTrigger {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }
}

impl fmt::Display for NodeRolloutTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for NodeRolloutTrigger {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "manual" => Ok(Self::Manual),
            "auto" => Ok(Self::Auto),
            other => Err(format!("unknown node rollout trigger '{other}'")),
        }
    }
}

impl NodeUpdateTrigger {
    /// Stable snake-case wire and database identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
            Self::Rollout => "rollout",
        }
    }
}

impl fmt::Display for NodeUpdateTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for NodeUpdateTrigger {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "manual" => Ok(Self::Manual),
            "auto" => Ok(Self::Auto),
            "rollout" => Ok(Self::Rollout),
            other => Err(format!("unknown node update trigger '{other}'")),
        }
    }
}

/// Node-local seed ISO payload (cloud-init YAML or Windows unattend XML) generated on a worker node.
///
/// [`fmt::Debug`] deliberately redacts file contents so plaintext guest passwords are never logged.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SeedSpec {
    /// ISO 9660 volume label (e.g. `"cidata"` or `"OEMDRV"`).
    pub volume_label: String,
    /// `(relative_path, raw_bytes)` entries to write into the ephemeral seed ISO.
    pub files: Vec<(String, Vec<u8>)>,
}

impl fmt::Debug for SeedSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.files.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("SeedSpec")
            .field("volume_label", &self.volume_label)
            .field("files", &names)
            .finish()
    }
}

impl From<crate::doctor::Status> for DoctorCheckStatus {
    fn from(value: crate::doctor::Status) -> Self {
        match value {
            crate::doctor::Status::Pass => Self::Pass,
            crate::doctor::Status::Warn => Self::Warn,
            crate::doctor::Status::Fail => Self::Fail,
        }
    }
}

impl From<crate::doctor::CheckResult> for DoctorCheck {
    fn from(value: crate::doctor::CheckResult) -> Self {
        Self {
            id: value.id,
            title: value.title,
            status: value.status.into(),
            detail: value.detail,
            fix: value.fix,
        }
    }
}

impl NodeDoctorResponse {
    /// Build a [`NodeDoctorResponse`] directly from [`crate::doctor::CheckResult`] items.
    pub fn from_checks(
        node_id: impl Into<String>,
        checks: Vec<crate::doctor::CheckResult>,
        checked_at: OffsetDateTime,
    ) -> Self {
        let summary = crate::doctor::summary(&checks);
        let exit_code = crate::doctor::exit_code(&checks);
        let checks = checks.into_iter().map(DoctorCheck::from).collect();
        Self {
            node_id: node_id.into(),
            checks,
            summary,
            exit_code,
            checked_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HostCapacity, OsFamily, Resources, SizePreset};

    #[test]
    fn node_info_roundtrips_json() {
        let info = NodeInfo {
            id: "mac-node".into(),
            name: "MacBook Pro".into(),
            provider: ProviderKind::Tart,
            arch: "aarch64".into(),
            supported_os: vec![OsFamily::MacOs],
            status: NodeStatus::Online,
            draining: false,
            schedulable: true,
            memory_reserve_mib: 8_192,
            max_vms: Some(1),
            labels: vec!["apple-silicon".into()],
            capabilities: NodeCapabilities::default(),
            version: Some("0.1.0".into()),
            version_status: NodeVersionStatus::UpToDate,
            last_seen_at: Some(OffsetDateTime::UNIX_EPOCH),
            capacity: Some(NodeCapacity {
                hostname: "macbook.local".into(),
                memory_total_mib: 49_152,
                memory_available_mib: 32_768,
                memory_reserved_mib: 8_192,
                disk_total_gib: 1000,
                disk_free_gib: 420,
                cpu_threads: 14,
                max_vms: 1,
                running_vms: 0,
                cached_images: vec!["ghcr.io/cirruslabs/macos-tahoe-base:latest".into()],
                cpu_usage_pct: Some(23.5),
                load_avg_1m: Some(1.5),
                load_avg_5m: Some(1.25),
                load_avg_15m: Some(1.0),
                swap_total_mib: Some(2048),
                swap_used_mib: Some(256),
                io_pressure_pct: Some(0.5),
                mem_pressure_pct: Some(12.0),
                disk_read_bytes_per_sec: Some(1024),
                disk_write_bytes_per_sec: Some(2048),
                net_rx_bytes_per_sec: Some(4096),
                net_tx_bytes_per_sec: Some(8192),
                cache_used_bytes: Some(1_073_741_824),
                wifi_adapters: Vec::new(),
            }),
            transport: Some(NodeTransportStats {
                ws_rtt_ms: Some(12),
                connected_since: Some(OffsetDateTime::UNIX_EPOCH),
                reconnect_count: 1,
                active_streams: 2,
            }),
            update_policy: NodeUpdateOverride::Inherit,
            target_triple: Some("aarch64-apple-darwin".into()),
            update_hold_reason: None,
            update_state: None,
            target_version: None,
            active_update_job_id: None,
            last_update_at: None,
            last_update_error: None,
        };

        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"status\":\"online\""));
        let decoded: NodeInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, info);

        // Legacy NodeCapacity without telemetry fields still deserializes cleanly.
        let legacy_cap: NodeCapacity = serde_json::from_str(
            r#"{
                "hostname": "old-node",
                "memory_total_mib": 16384,
                "memory_available_mib": 8192,
                "memory_reserved_mib": 2048,
                "disk_total_gib": 500,
                "disk_free_gib": 250,
                "cpu_threads": 8,
                "max_vms": 4,
                "running_vms": 1
            }"#,
        )
        .unwrap();
        assert!(legacy_cap.cpu_usage_pct.is_none());
        assert!(legacy_cap.cache_used_bytes.is_none());
        let val = serde_json::to_value(&legacy_cap).unwrap();
        assert!(val.get("cpu_usage_pct").is_none());
        assert!(val.get("cache_used_bytes").is_none());
    }

    #[test]
    fn remote_ops_and_metrics_dtos_roundtrip() {
        let doc = NodeDoctorResponse::from_checks(
            "kvm-main",
            vec![crate::doctor::CheckResult {
                id: "kvm".into(),
                title: "KVM".into(),
                status: crate::doctor::Status::Pass,
                detail: "available".into(),
                fix: None,
            }],
            OffsetDateTime::UNIX_EPOCH,
        );
        assert_eq!(doc.exit_code, 0);
        let doc_val = serde_json::to_value(&doc).unwrap();
        assert!(doc_val["checks"][0].get("fix").is_none());
        let decoded: NodeDoctorResponse = serde_json::from_value(doc_val).unwrap();
        assert_eq!(decoded, doc);

        let evict_req = EvictCacheRequest {
            sha256s: vec!["a".repeat(64)],
            all_unused: false,
        };
        let evict_json = serde_json::to_string(&evict_req).unwrap();
        assert_eq!(
            serde_json::from_str::<EvictCacheRequest>(&evict_json).unwrap(),
            evict_req
        );

        let history = NodeMetricsHistory {
            node_id: "kvm-main".into(),
            points: vec![NodeMetricsPoint {
                ts: OffsetDateTime::UNIX_EPOCH,
                cpu_usage_pct: Some(15.0),
                load_avg_1m: None,
                memory_used_mib: 4096,
                memory_total_mib: 32768,
                disk_used_gib: 120,
                disk_total_gib: 1000,
                disk_read_bytes_per_sec: None,
                disk_write_bytes_per_sec: None,
                net_rx_bytes_per_sec: None,
                net_tx_bytes_per_sec: None,
                running_vms: 2,
                ws_rtt_ms: Some(4),
            }],
        };
        let hist_val = serde_json::to_value(&history).unwrap();
        assert!(hist_val["points"][0].get("load_avg_1m").is_none());
        assert_eq!(
            serde_json::from_value::<NodeMetricsHistory>(hist_val).unwrap(),
            history
        );
    }

    #[test]
    fn host_capacity_defaults_empty_nodes() {
        let json = r#"{
            "hostname": "labhost",
            "memory_total_mib": 65536,
            "memory_available_mib": 40000,
            "memory_reserved_mib": 8192,
            "disk_total_gib": 2000,
            "disk_free_gib": 1000,
            "cpu_threads": 16
        }"#;
        let cap: HostCapacity = serde_json::from_str(json).unwrap();
        assert!(cap.nodes.is_empty());
        assert!(cap.storage.is_empty());
    }

    #[test]
    fn node_capabilities_defaults_and_roundtrips_json() {
        let empty: NodeCapabilities = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, NodeCapabilities::default());
        assert!(!empty.live_snapshots);
        assert!(!empty.net_slow_tc);

        let kvm = NodeCapabilities {
            live_snapshots: true,
            hibernate: true,
            send_key: true,
            send_mouse: true,
            net_offline: true,
            net_isolated: true,
            net_slow_tc: true,
            flatten_disk: true,
            archive_export: true,
            domain_stats: true,
            cdrom_media: true,
            remote_update: true,
            thermal_sensors: true,
            battery_emulation: true,
            wifi_passthrough: true,
        };
        let json = serde_json::to_string(&kvm).unwrap();
        let decoded: NodeCapabilities = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, kvm);
    }

    #[test]
    fn macos_resource_presets_match_spec() {
        assert_eq!(
            Resources::preset(&SizePreset::Small, &OsFamily::MacOs),
            Some(Resources {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 50,
            })
        );
        assert_eq!(
            Resources::preset(&SizePreset::Medium, &OsFamily::MacOs),
            Some(Resources {
                vcpus: 6,
                memory_mib: 12_288,
                disk_gib: 64,
            })
        );
        assert_eq!(
            Resources::preset(&SizePreset::Large, &OsFamily::MacOs),
            Some(Resources {
                vcpus: 8,
                memory_mib: 16_384,
                disk_gib: 80,
            })
        );
        assert_eq!(
            Resources::preset(&SizePreset::Custom, &OsFamily::MacOs),
            None
        );
    }

    #[test]
    fn seed_spec_debug_redacts_file_contents() {
        let spec = SeedSpec {
            volume_label: "cidata".into(),
            files: vec![("user-data".into(), b"super-secret-password".to_vec())],
        };
        let rendered = format!("{spec:?}");
        assert!(rendered.contains("cidata"));
        assert!(rendered.contains("user-data"));
        assert!(!rendered.contains("super-secret-password"));
    }

    #[test]
    fn multi_node_and_upload_types_roundtrip_json() {
        let status = NodeVersionStatus::UpdateAvailable;
        assert_eq!(
            serde_json::to_string(&status).unwrap(),
            "\"update_available\""
        );

        let image_ref = ImageRef::Artifact {
            image_id: Uuid::nil(),
            sha256: "a".repeat(64),
            size_bytes: 1_024,
            format: "qcow2".into(),
        };
        let json = serde_json::to_string(&image_ref).unwrap();
        assert!(json.contains("\"kind\":\"artifact\""));
        assert_eq!(serde_json::from_str::<ImageRef>(&json).unwrap(), image_ref);

        let oci = ImageRef::Oci {
            reference: "ghcr.io/example/macos:latest".into(),
        };
        let oci_json = serde_json::to_string(&oci).unwrap();
        assert!(oci_json.contains("\"kind\":\"oci\""));
        assert_eq!(serde_json::from_str::<ImageRef>(&oci_json).unwrap(), oci);

        let start_resp = StartUploadResponse {
            upload_id: Uuid::nil(),
            mode: UploadMode::PresignedMultipart,
            part_size_bytes: 64 * 1024 * 1024,
            expires_at: OffsetDateTime::UNIX_EPOCH,
        };
        let resp_json = serde_json::to_string(&start_resp).unwrap();
        assert!(resp_json.contains("\"mode\":\"presigned_multipart\""));
        assert_eq!(
            serde_json::from_str::<StartUploadResponse>(&resp_json).unwrap(),
            start_resp
        );
    }

    #[test]
    fn node_update_contracts_roundtrip_and_omit_none_optionals() {
        for state in [
            NodeUpdateState::Queued,
            NodeUpdateState::Staging,
            NodeUpdateState::Draining,
            NodeUpdateState::Quiescing,
            NodeUpdateState::Applying,
            NodeUpdateState::Restarting,
            NodeUpdateState::Verifying,
            NodeUpdateState::Succeeded,
            NodeUpdateState::RolledBack,
            NodeUpdateState::Failed,
            NodeUpdateState::Cancelled,
        ] {
            let s = state.to_string();
            assert_eq!(s.parse::<NodeUpdateState>().unwrap(), state);
            let json = serde_json::to_string(&state).unwrap();
            assert_eq!(
                serde_json::from_str::<NodeUpdateState>(&json).unwrap(),
                state
            );
            assert_eq!(state.is_active(), !state.is_terminal());
        }
        assert!(NodeUpdateState::Quiescing.is_cancellable());
        assert!(!NodeUpdateState::Applying.is_cancellable());
        assert!(!NodeUpdateState::Restarting.is_cancellable());
        assert!(!NodeUpdateState::Verifying.is_cancellable());

        for drain in [
            NodeUpdateDrainMode::Auto,
            NodeUpdateDrainMode::Quiesce,
            NodeUpdateDrainMode::WaitIdle,
            NodeUpdateDrainMode::HibernateVms,
            NodeUpdateDrainMode::StopVms,
        ] {
            assert_eq!(
                drain.to_string().parse::<NodeUpdateDrainMode>().unwrap(),
                drain
            );
        }
        for mode in [NodeUpdatePolicyMode::Manual, NodeUpdatePolicyMode::Auto] {
            assert_eq!(
                mode.to_string().parse::<NodeUpdatePolicyMode>().unwrap(),
                mode
            );
        }
        for ov in [
            NodeUpdateOverride::Inherit,
            NodeUpdateOverride::Auto,
            NodeUpdateOverride::Manual,
            NodeUpdateOverride::Pinned,
        ] {
            assert_eq!(ov.to_string().parse::<NodeUpdateOverride>().unwrap(), ov);
        }
        for rs in [
            NodeRolloutState::Running,
            NodeRolloutState::Paused,
            NodeRolloutState::Completed,
            NodeRolloutState::Cancelled,
        ] {
            assert_eq!(rs.to_string().parse::<NodeRolloutState>().unwrap(), rs);
        }
        for rt in [NodeRolloutTrigger::Manual, NodeRolloutTrigger::Auto] {
            assert_eq!(rt.to_string().parse::<NodeRolloutTrigger>().unwrap(), rt);
        }
        for ut in [
            NodeUpdateTrigger::Manual,
            NodeUpdateTrigger::Auto,
            NodeUpdateTrigger::Rollout,
        ] {
            assert_eq!(ut.to_string().parse::<NodeUpdateTrigger>().unwrap(), ut);
        }

        let policy: NodeUpdatePolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(policy, NodeUpdatePolicy::default());
        assert_eq!(policy.mode, NodeUpdatePolicyMode::Manual);
        assert_eq!(policy.drain_mode, NodeUpdateDrainMode::Auto);
        assert_eq!(policy.max_concurrent, 1);
        assert!(policy.pause_on_failure);
        assert!(policy.auto_cordon);
        assert_eq!(policy.drain_timeout_secs, 900);
        let policy_val = serde_json::to_value(&policy).unwrap();
        assert!(policy_val.get("maintenance_window").is_none());

        let rollout = NodeRolloutStatus {
            id: Uuid::nil(),
            state: NodeRolloutState::Paused,
            trigger: NodeRolloutTrigger::Auto,
            target_version: "0.4.0".into(),
            drain_mode: NodeUpdateDrainMode::Auto,
            max_concurrent: 1,
            pause_on_failure: true,
            node_ids: vec!["kvm-1".into(), "mac-1".into()],
            completed_node_ids: vec!["kvm-1".into()],
            skipped_node_ids: Vec::new(),
            failed_node_id: Some("mac-1".into()),
            pause_reason: Some("node_failed".into()),
            last_error: Some(ApiError {
                code: "backend".into(),
                message: "doctor failed".into(),
                hint: None,
                field: None,
            }),
            created_by: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            finished_at: None,
        };
        let rollout_val = serde_json::to_value(&rollout).unwrap();
        assert!(rollout_val.get("created_by").is_none());
        assert!(rollout_val.get("finished_at").is_none());
        assert_eq!(
            serde_json::from_value::<NodeRolloutStatus>(rollout_val).unwrap(),
            rollout
        );

        let ev = crate::Event::NodeRollout(rollout.clone());
        let ev_json = serde_json::to_string(&ev).unwrap();
        assert!(ev_json.contains(r#""type":"node_rollout""#));
        assert_eq!(serde_json::from_str::<crate::Event>(&ev_json).unwrap(), ev);

        let overview = NodeUpdateOverview {
            controller_version: "0.4.0".into(),
            policy,
            rollout: Some(rollout),
            recent_updates: vec![NodeUpdateRecord {
                id: Uuid::nil(),
                node_id: "kvm-1".into(),
                rollout_id: None,
                job_id: Some(Uuid::nil()),
                trigger: NodeUpdateTrigger::Manual,
                state: NodeUpdateState::Succeeded,
                from_version: Some("0.3.2".into()),
                to_version: "0.4.0".into(),
                drain_mode: NodeUpdateDrainMode::Quiesce,
                error: None,
                started_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
                finished_at: Some(OffsetDateTime::UNIX_EPOCH),
            }],
            hosted_releases: vec![NodeReleaseAsset {
                version: "0.4.0".into(),
                target_triple: "x86_64-unknown-linux-gnu".into(),
                filename: "lab-node-v0.4.0-x86_64-unknown-linux-gnu".into(),
                sha256: "e".repeat(64),
                size_bytes: 12_345_678,
                uploaded_at: OffsetDateTime::UNIX_EPOCH,
            }],
        };
        let ov_val = serde_json::to_value(&overview).unwrap();
        assert!(ov_val["recent_updates"][0].get("rollout_id").is_none());
        assert!(ov_val["recent_updates"][0].get("error").is_none());
        assert_eq!(ov_val["hosted_releases"][0]["version"], "0.4.0");
        assert_eq!(
            serde_json::from_value::<NodeUpdateOverview>(ov_val).unwrap(),
            overview
        );

        let staged = StagedUpdateInfo {
            target_version: "0.4.0".into(),
            target_triple: "x86_64-unknown-linux-gnu".into(),
            sha256: "a".repeat(64),
            already_installed: false,
        };
        let staged_json = serde_json::to_string(&staged).unwrap();
        assert_eq!(
            serde_json::from_str::<StagedUpdateInfo>(&staged_json).unwrap(),
            staged
        );

        let ack = ApplyUpdateAck { will_restart: true };
        assert_eq!(
            serde_json::from_str::<ApplyUpdateAck>(&serde_json::to_string(&ack).unwrap()).unwrap(),
            ack
        );

        for report in [
            WorkerUpdateBootReport::PendingVerification {
                update_id: Uuid::nil(),
                previous_version: "0.3.2".into(),
            },
            WorkerUpdateBootReport::RolledBack {
                update_id: Uuid::nil(),
                attempted_version: "0.4.0".into(),
                reason: "crash on boot".into(),
            },
        ] {
            let rj = serde_json::to_string(&report).unwrap();
            assert_eq!(
                serde_json::from_str::<WorkerUpdateBootReport>(&rj).unwrap(),
                report
            );
        }

        // System-initiated UpdateNode job omits user_id when None.
        let sys_job = Job {
            id: Uuid::nil(),
            kind: crate::JobKind::UpdateNode,
            state: crate::JobState::Running,
            machine_id: None,
            machine_name: None,
            machine_imported: None,
            user_id: None,
            message: "Updating kvm-1".into(),
            progress: Some(0.5),
            eta_seconds: None,
            step_index: Some(0),
            step_count: Some(6),
            step_label: Some("Download and verify worker binary".into()),
            steps: vec!["Download and verify worker binary".into()],
            error: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        };
        let job_val = serde_json::to_value(&sys_job).unwrap();
        assert!(job_val.get("user_id").is_none());
        assert_eq!(job_val["kind"], "update_node");
        assert_eq!(serde_json::from_value::<Job>(job_val).unwrap(), sys_job);
    }
}
