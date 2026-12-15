//! Server-side WebSocket session manager ([`NodeSession`]) implementing Protocol v2:
//! handshake validation, atomic session replacement, priority control lane, non-blocking
//! frame reader, per-stream credit flow control, streaming `RpcProgress`/`RpcLog`/`RpcCancel`,
//! and liveness supervision.

use std::collections::HashMap;
use std::fmt::{self, Display};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use lab_core::{
    ApplyUpdateAck, EvictCacheResponse, LabError, LabResult, NodeCapacity, NodeDoctorResponse,
    NodeInfo, NodeStatus, NodeTransportStats, NodeUpdateOverride, OsFamily, ProviderKind,
    StagedUpdateInfo, WorkerUpdateBootReport,
};
use time::OffsetDateTime;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub use lab_node_proto::mux::StreamEvent;
use lab_node_proto::mux::{
    HandshakeReadError, MuxStreamTable, WriterExit, flush_rx_credits, read_handshake_text,
    run_priority_writer, send_credited_chunk, send_stream_close, try_flush_rx_credits,
};
use lab_node_proto::protocol::{
    DEFAULT_ARTIFACT_CHUNK_BYTES, DEFAULT_STREAM_CREDIT_WINDOW, HANDSHAKE_TIMEOUT,
    LIVENESS_TIMEOUT, MIN_UPDATE_PROTOCOL_VERSION, NodeCapabilities, NodeMessage, NodeRpcOp,
    NodeRpcResult, PROTOCOL_VERSION, RpcError, StreamTarget, WsFrame,
};
use lab_node_proto::util::{
    lock_unpoison, read_unpoison, saturating_sub_atomic, send_json, try_send_json, write_unpoison,
};

/// Bounded high-priority outbound control queue (`Ping`, `Pong`, `Rpc*`, `StreamCredit`, etc.).
const CONTROL_QUEUE_CAP: usize = 256;
/// Bounded outbound bulk data queue (binary stream chunks and in-band clean end-of-stream markers).
const DATA_QUEUE_CAP: usize = 256;
/// Bounded per-RPC update queue (`RpcProgress`/`RpcLog`) to prevent OOM `DoS` from noisy workers.
const RPC_UPDATES_QUEUE_CAP: usize = 512;
/// Maximum wait when sending a clean `StreamClose` frame on a potentially wedged socket.
const STREAM_CLOSE_SEND_TIMEOUT: Duration = Duration::from_secs(2);
/// Default timeout for remote node diagnostic runs (`NodeRpcOp::Doctor`).
const DOCTOR_RPC_TIMEOUT: Duration = Duration::from_secs(60);
/// Default timeout for remote node cache eviction (`NodeRpcOp::EvictCache`).
const EVICT_CACHE_RPC_TIMEOUT: Duration = Duration::from_secs(60);

/// Context from a worker's `Hello` handshake passed to [`HandshakePolicy`] during `accept_session`.
#[derive(Debug, Clone)]
pub struct HandshakeContext<'a> {
    /// Worker binary semver string (`Hello.node_version`).
    pub node_version: &'a str,
    /// Negotiated wire protocol version in `[MIN_UPDATE_PROTOCOL_VERSION, PROTOCOL_VERSION]`.
    pub negotiated_protocol_version: u32,
    /// Dynamically probed feature capabilities advertised in `Hello`.
    pub capabilities: &'a NodeCapabilities,
    /// Rust release target triple advertised in `Hello`, if present.
    pub target_triple: Option<&'a str>,
}

/// Session admission decision returned by [`HandshakePolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeDecision {
    /// Admit a normal full-capability session (`Welcome.update_only = false`).
    Normal,
    /// Admit a restricted version-skew recovery session (`Welcome.update_only = true`): only
    /// update RPCs, `Doctor`, and `Heartbeat` are permitted; hypervisor RPCs and streams are rejected.
    UpdateOnly,
    /// Reject the handshake with a WebSocket close reason.
    Reject(String),
}

/// Controller callback deciding whether a connecting worker enters normal, `update_only`, or
/// rejected mode based on semver and negotiated protocol compatibility.
pub type HandshakePolicy = Arc<dyn Fn(&HandshakeContext<'_>) -> HandshakeDecision + Send + Sync>;

/// Lifecycle and telemetry events emitted by a [`NodeSession`] for controller observers.
#[derive(Debug, Clone)]
pub enum NodeSessionEvent {
    /// Worker completed `Hello`/`Welcome` and became online.
    Connected {
        node_id: String,
        capacity: NodeCapacity,
        transport: NodeTransportStats,
        protocol_version: u32,
        boot_id: Option<String>,
        target_triple: Option<String>,
        update_report: Option<WorkerUpdateBootReport>,
        update_only: bool,
    },
    /// Worker sent a periodic `Heartbeat` with updated capacity and transport metrics.
    Heartbeat {
        node_id: String,
        capacity: NodeCapacity,
        transport: NodeTransportStats,
    },
    /// Active session ended and the node transitioned to offline.
    Disconnected { node_id: String, reason: String },
}

/// Non-blocking observer callback invoked by [`NodeSession`] outside its internal locks.
pub type NodeSessionEventListener = Arc<dyn Fn(NodeSessionEvent) + Send + Sync>;

/// Server-side configuration for a [`NodeSession`] bound to one authenticated node identity.
#[derive(Clone)]
pub struct NodeSessionConfig {
    /// Authoritative node identifier derived from DB authentication (`Hello.node_id` must match).
    pub node_id: String,
    /// Fallback display name shown before the node connects.
    pub node_name: String,
    /// Optional provider pin from the DB `nodes` row (`Hello.provider` must match if set).
    pub expected_provider: Option<ProviderKind>,
    /// Owning `labd` instance id sent in `Welcome` for ADR-0003 domain isolation.
    pub labd_instance_id: String,
    /// Optional server-side concurrent VM cap (`None` = unlimited, e.g. KVM; `Some(1..=2)` on macOS).
    pub max_vms: Option<u32>,
    /// Server-side authoritative RAM reserve in MiB advertised in `Welcome`.
    pub memory_reserve_mib: u64,
    /// Fixed chunk/part size for artifact uploads (defaults to 64 MiB).
    pub artifact_chunk_bytes: u64,
    /// Pinned R2/S3 storage origin advertised in `Welcome` (`None` = `LocalFS`).
    pub artifact_storage_origin: Option<String>,
    /// Maximum idle duration without inbound frames before tearing down a stalled session.
    pub liveness_timeout: Duration,
    /// Per-stream credit window in bytes limiting in-flight data per multiplexed stream.
    pub stream_credit_window: u32,
    /// Controller semver version string advertised in `Welcome.controller_version`.
    pub controller_version: Option<String>,
    /// Optional policy callback deciding whether a worker enters normal, `update_only`, or rejected mode.
    pub handshake_policy: Option<HandshakePolicy>,
}

impl fmt::Debug for NodeSessionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeSessionConfig")
            .field("node_id", &self.node_id)
            .field("node_name", &self.node_name)
            .field("expected_provider", &self.expected_provider)
            .field("labd_instance_id", &self.labd_instance_id)
            .field("max_vms", &self.max_vms)
            .field("memory_reserve_mib", &self.memory_reserve_mib)
            .field("artifact_chunk_bytes", &self.artifact_chunk_bytes)
            .field("artifact_storage_origin", &self.artifact_storage_origin)
            .field("liveness_timeout", &self.liveness_timeout)
            .field("stream_credit_window", &self.stream_credit_window)
            .field("controller_version", &self.controller_version)
            .field("has_handshake_policy", &self.handshake_policy.is_some())
            .finish()
    }
}

impl NodeSessionConfig {
    /// Build a [`NodeSessionConfig`] with Protocol v2 defaults.
    pub fn new(
        node_id: impl Into<String>,
        node_name: impl Into<String>,
        labd_instance_id: impl Into<String>,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            node_name: node_name.into(),
            expected_provider: None,
            labd_instance_id: labd_instance_id.into(),
            max_vms: None,
            memory_reserve_mib: 0,
            artifact_chunk_bytes: DEFAULT_ARTIFACT_CHUNK_BYTES,
            artifact_storage_origin: None,
            liveness_timeout: LIVENESS_TIMEOUT,
            stream_credit_window: DEFAULT_STREAM_CREDIT_WINDOW,
            controller_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            handshake_policy: None,
        }
    }

    #[must_use]
    pub const fn with_expected_provider(mut self, provider: ProviderKind) -> Self {
        self.expected_provider = Some(provider);
        self
    }

    #[must_use]
    pub const fn with_max_vms(mut self, max_vms: Option<u32>) -> Self {
        self.max_vms = max_vms;
        self
    }

    #[must_use]
    pub const fn with_memory_reserve_mib(mut self, reserve_mib: u64) -> Self {
        self.memory_reserve_mib = reserve_mib;
        self
    }

    #[must_use]
    pub fn with_artifact_storage_origin(mut self, origin: Option<String>) -> Self {
        self.artifact_storage_origin = origin;
        self
    }

    #[must_use]
    pub const fn with_liveness_timeout(mut self, timeout: Duration) -> Self {
        self.liveness_timeout = timeout;
        self
    }

    #[must_use]
    pub const fn with_stream_credit_window(mut self, window_bytes: u32) -> Self {
        self.stream_credit_window = window_bytes;
        self
    }

    #[must_use]
    pub fn with_controller_version(mut self, version: Option<String>) -> Self {
        self.controller_version = version;
        self
    }

    #[must_use]
    pub fn with_handshake_policy(mut self, policy: HandshakePolicy) -> Self {
        self.handshake_policy = Some(policy);
        self
    }
}

/// Snapshot of live metadata observed from a connected (or previously connected) worker node.
#[derive(Debug, Clone)]
pub struct NodeSessionSnapshot {
    pub node_id: String,
    pub node_name: String,
    pub provider: Option<ProviderKind>,
    pub arch: Option<String>,
    pub supported_os: Vec<OsFamily>,
    pub status: NodeStatus,
    pub version: Option<String>,
    pub protocol_version: Option<u32>,
    pub boot_id: Option<String>,
    pub target_triple: Option<String>,
    pub update_report: Option<WorkerUpdateBootReport>,
    pub update_only: bool,
    pub last_seen_at: Option<OffsetDateTime>,
    pub capacity: Option<NodeCapacity>,
    pub capabilities: NodeCapabilities,
    pub effective_max_vms: Option<u32>,
    pub transport: NodeTransportStats,
}

/// Streaming callbacks and cooperative cancellation token for a single remote RPC invocation.
#[derive(Default)]
pub struct RpcOptions<'a> {
    /// Invoked whenever the worker emits [`NodeMessage::RpcProgress`].
    pub on_progress: Option<&'a (dyn Fn(f32) + Send + Sync)>,
    /// Invoked whenever the worker emits [`NodeMessage::RpcLog`].
    pub on_log: Option<&'a (dyn Fn(&str) + Send + Sync)>,
    /// Cancelling this token sends [`NodeMessage::RpcCancel`] to the worker and aborts waiting.
    pub cancel: Option<CancellationToken>,
}

enum RpcUpdate {
    Progress(f32),
    Log(String),
}

struct PendingRpc {
    reply_tx: oneshot::Sender<Result<NodeRpcResult, RpcError>>,
    updates_tx: Option<mpsc::Sender<RpcUpdate>>,
    dropped_updates: Arc<AtomicU64>,
}

struct PendingRpcGuard {
    id: u64,
    pending_rpcs: RpcMap,
    control_tx: mpsc::Sender<WsFrame>,
    armed: bool,
}

impl PendingRpcGuard {
    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingRpcGuard {
    fn drop(&mut self) {
        if self.armed && lock_unpoison(&self.pending_rpcs).remove(&self.id).is_some() {
            try_send_json(&self.control_tx, &NodeMessage::RpcCancel { id: self.id });
        }
    }
}

struct OpeningStreamGuard {
    stream_id: u32,
    streams: MuxStreamTable,
    control_tx: mpsc::Sender<WsFrame>,
    armed: bool,
}

impl OpeningStreamGuard {
    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OpeningStreamGuard {
    fn drop(&mut self) {
        if self.armed && self.streams.remove_and_close(self.stream_id).is_some() {
            try_send_json(
                &self.control_tx,
                &NodeMessage::StreamClose {
                    stream_id: self.stream_id,
                    bytes_transferred: None,
                    error: Some(RpcError::cancelled("Stream open cancelled")),
                },
            );
        }
    }
}

type RpcMap = Arc<Mutex<HashMap<u64, PendingRpc>>>;

#[derive(Clone)]
struct ActiveSession {
    session_id: u64,
    protocol_version: u32,
    boot_id: Option<String>,
    target_triple: Option<String>,
    update_report: Option<WorkerUpdateBootReport>,
    update_only: bool,
    control_tx: mpsc::Sender<WsFrame>,
    data_tx: mpsc::Sender<WsFrame>,
    pending_rpcs: RpcMap,
    streams: MuxStreamTable,
    cancel: CancellationToken,
    credit_window: u32,
}

impl ActiveSession {
    fn fail_all(&self, reason: &str) {
        self.cancel.cancel();
        let err = RpcError::backend(
            reason,
            Some("Wait for the worker node to reconnect and retry."),
        );
        {
            let mut rpcs = lock_unpoison(&self.pending_rpcs);
            for (_, pending) in rpcs.drain() {
                let _ = pending.reply_tx.send(Err(err.clone()));
            }
        }
        self.streams.fail_all(Some(&err));
    }
}

struct SessionState {
    name: String,
    provider: Option<ProviderKind>,
    arch: Option<String>,
    supported_os: Vec<OsFamily>,
    status: NodeStatus,
    version: Option<String>,
    protocol_version: Option<u32>,
    boot_id: Option<String>,
    target_triple: Option<String>,
    update_report: Option<WorkerUpdateBootReport>,
    update_only: bool,
    last_seen_at: Option<OffsetDateTime>,
    capacity: Option<NodeCapacity>,
    capabilities: NodeCapabilities,
    configured_memory_reserve_mib: u64,
    configured_max_vms: Option<u32>,
    effective_max_vms: Option<u32>,
    ws_rtt_ms: Option<u64>,
    connected_since: Option<OffsetDateTime>,
    has_ever_connected: bool,
    reconnect_count: u64,
    active: Option<ActiveSession>,
}

impl SessionState {
    fn apply_policy_to_capacity(&self, mut cap: NodeCapacity) -> NodeCapacity {
        cap.memory_reserved_mib = self.configured_memory_reserve_mib;
        if let Some(limit) = self.effective_max_vms {
            cap.max_vms = limit;
        }
        cap
    }
}

/// Coordinates the active outbound WebSocket session of one authenticated worker node.
///
/// Cheap to share behind `Arc<NodeSession>`. Safe to call concurrently from HTTP handlers,
/// [`crate::RemoteProvider`] jobs, and [`crate::TcpBridge`] console relays.
pub struct NodeSession {
    config: NodeSessionConfig,
    state: RwLock<SessionState>,
    event_listener: RwLock<Option<NodeSessionEventListener>>,
    quiescing: AtomicBool,
    next_session_id: AtomicU64,
    next_rpc_id: AtomicU64,
    next_stream_id: AtomicU32,
    dropped_rpc_updates: AtomicU64,
}

impl NodeSession {
    /// Create a new [`NodeSession`] starting in [`NodeStatus::Offline`].
    pub fn new(config: NodeSessionConfig) -> Self {
        let initial_name = config.node_name.clone();
        let initial_provider = config.expected_provider;
        let initial_memory_reserve_mib = config.memory_reserve_mib;
        let initial_max_vms = config.max_vms;
        Self {
            config,
            state: RwLock::new(SessionState {
                name: initial_name,
                provider: initial_provider,
                arch: None,
                supported_os: Vec::new(),
                status: NodeStatus::Offline,
                version: None,
                protocol_version: None,
                boot_id: None,
                target_triple: None,
                update_report: None,
                update_only: false,
                last_seen_at: None,
                capacity: None,
                capabilities: NodeCapabilities::default(),
                configured_memory_reserve_mib: initial_memory_reserve_mib,
                configured_max_vms: initial_max_vms,
                effective_max_vms: initial_max_vms,
                ws_rtt_ms: None,
                connected_since: None,
                has_ever_connected: false,
                reconnect_count: 0,
                active: None,
            }),
            event_listener: RwLock::new(None),
            quiescing: AtomicBool::new(false),
            next_session_id: AtomicU64::new(1),
            next_rpc_id: AtomicU64::new(1),
            next_stream_id: AtomicU32::new(1),
            dropped_rpc_updates: AtomicU64::new(0),
        }
    }

    /// Attach or replace the non-blocking observer callback invoked on connect, heartbeat, and
    /// disconnect transitions (always called with zero internal locks held).
    pub fn set_event_listener(&self, listener: NodeSessionEventListener) {
        *write_unpoison(&self.event_listener) = Some(listener);
    }

    fn emit_event(&self, event: NodeSessionEvent) {
        let listener = read_unpoison(&self.event_listener).clone();
        if let Some(cb) = listener {
            cb(event);
        }
    }

    /// Live WebSocket transport health metrics (RTT, connect time, reconnects, active streams).
    #[must_use]
    pub fn transport_stats(&self) -> NodeTransportStats {
        let (ws_rtt_ms, connected_since, reconnect_count, streams) = {
            let s = read_unpoison(&self.state);
            (
                s.ws_rtt_ms,
                s.connected_since,
                s.reconnect_count,
                s.active.as_ref().map(|a| a.streams.clone()),
            )
        };
        let active_streams = streams.map_or(0, |m| u32::try_from(m.len()).unwrap_or(u32::MAX));
        NodeTransportStats {
            ws_rtt_ms,
            connected_since,
            reconnect_count,
            active_streams,
        }
    }

    /// Total `RpcProgress`/`RpcLog` updates dropped due to bounded queue saturation.
    pub fn dropped_rpc_updates(&self) -> u64 {
        self.dropped_rpc_updates.load(Ordering::Relaxed)
    }

    /// Configured authoritative node id.
    pub fn node_id(&self) -> &str {
        &self.config.node_id
    }

    /// Whether the worker node currently has a live WebSocket session.
    pub fn is_online(&self) -> bool {
        let s = read_unpoison(&self.state);
        s.status == NodeStatus::Online && s.active.is_some()
    }

    /// Whether the currently active session is restricted to `update_only` recovery mode.
    pub fn is_update_only(&self) -> bool {
        read_unpoison(&self.state)
            .active
            .as_ref()
            .is_some_and(|a| a.update_only)
    }

    /// Enable or disable the transient in-memory quiesce gate used right before restarting a node
    /// for an update. While enabled, non-update RPCs and streams are rejected with `Conflict`.
    pub fn set_quiescing(&self, quiescing: bool) {
        self.quiescing.store(quiescing, Ordering::Release);
    }

    /// Returns `true` while the transient update quiesce gate is active on this node.
    pub fn is_quiescing(&self) -> bool {
        self.quiescing.load(Ordering::Acquire)
    }

    /// Number of currently in-flight RPCs on the active session (`0` when offline).
    #[must_use]
    pub fn active_rpc_count(&self) -> usize {
        let rpcs = read_unpoison(&self.state)
            .active
            .as_ref()
            .map(|a| a.pending_rpcs.clone());
        rpcs.map_or(0, |m| lock_unpoison(&m).len())
    }

    /// Number of currently open multiplexed binary streams on the active session (`0` when offline).
    #[must_use]
    pub fn active_stream_count(&self) -> usize {
        read_unpoison(&self.state)
            .active
            .as_ref()
            .map_or(0, |a| a.streams.len())
    }

    /// Update the controller-configured RAM reserve and VM concurrency cap live so capacity
    /// snapshots, heartbeats, and future `Welcome` handshakes reflect admin edits immediately
    /// without restarting `labd`.
    pub fn update_policy(&self, memory_reserve_mib: u64, max_vms: Option<u32>) {
        let mut st = write_unpoison(&self.state);
        st.configured_memory_reserve_mib = memory_reserve_mib;
        st.configured_max_vms = max_vms;
        st.effective_max_vms = max_vms;
    }

    /// Current effective VM concurrency cap (`None` = unlimited).
    pub fn effective_max_vms(&self) -> Option<u32> {
        read_unpoison(&self.state).effective_max_vms
    }

    /// Latest capacity snapshot reported by the node.
    pub fn capacity(&self) -> Option<NodeCapacity> {
        let s = read_unpoison(&self.state);
        s.capacity.clone().map(|c| s.apply_policy_to_capacity(c))
    }

    /// Remove `sha256` (case-insensitive) from this session's in-memory `capacity.cached_images`
    /// immediately after a confirmed eviction so `GET /api/nodes` and the scheduler don't wait
    /// for the next worker heartbeat.
    pub fn remove_cached_image(&self, sha256: &str) {
        let mut st = write_unpoison(&self.state);
        if let Some(cap) = st.capacity.as_mut() {
            cap.cached_images
                .retain(|c| !c.eq_ignore_ascii_case(sha256));
        }
    }

    async fn call_expect<T>(
        &self,
        op_name: &str,
        op: NodeRpcOp,
        timeout: Duration,
        opts: RpcOptions<'_>,
        extract: impl FnOnce(NodeRpcResult) -> Result<T, Box<NodeRpcResult>>,
    ) -> LabResult<T> {
        let reply = self.call_with_options(op, timeout, opts).await?;
        extract(reply).map_err(|other| {
            LabError::backend(
                format!(
                    "Node '{}' returned an unexpected reply to {op_name}: {other:?}",
                    self.config.node_id
                ),
                None,
            )
        })
    }

    /// Best-effort targeted eviction of `sha256` from this worker's local artifact cache.
    pub async fn evict_image(&self, sha256: &str, timeout: Duration) -> LabResult<bool> {
        let absent = self
            .call_expect(
                "evict_image",
                NodeRpcOp::EvictImage {
                    sha256: sha256.to_owned(),
                },
                timeout,
                RpcOptions::default(),
                |r| match r {
                    NodeRpcResult::Bool(b) => Ok(b),
                    other => Err(Box::new(other)),
                },
            )
            .await?;
        if absent {
            self.remove_cached_image(sha256);
        }
        Ok(absent)
    }

    /// Run host diagnostics (`NodeRpcOp::Doctor`) on the connected worker node.
    pub async fn doctor(&self) -> LabResult<NodeDoctorResponse> {
        self.doctor_with_timeout(DOCTOR_RPC_TIMEOUT).await
    }

    /// Run host diagnostics (`NodeRpcOp::Doctor`) on the connected worker node with an explicit timeout.
    pub async fn doctor_with_timeout(&self, timeout: Duration) -> LabResult<NodeDoctorResponse> {
        let mut report = self
            .call_expect(
                "doctor",
                NodeRpcOp::Doctor,
                timeout,
                RpcOptions::default(),
                |r| match r {
                    NodeRpcResult::Doctor(d) => Ok(d),
                    other => Err(Box::new(other)),
                },
            )
            .await?;
        if report.node_id.is_empty() {
            report.node_id.clone_from(&self.config.node_id);
        }
        Ok(report)
    }

    /// Evict specific SHA-256 digests and/or all unused cached artifacts (`NodeRpcOp::EvictCache`).
    pub async fn evict_cache(
        &self,
        sha256s: Vec<String>,
        all_unused: bool,
    ) -> LabResult<EvictCacheResponse> {
        self.evict_cache_with_timeout(sha256s, all_unused, EVICT_CACHE_RPC_TIMEOUT)
            .await
    }

    /// Evict cached artifacts (`NodeRpcOp::EvictCache`) with an explicit timeout.
    pub async fn evict_cache_with_timeout(
        &self,
        sha256s: Vec<String>,
        all_unused: bool,
        timeout: Duration,
    ) -> LabResult<EvictCacheResponse> {
        let resp = self
            .call_expect(
                "evict_cache",
                NodeRpcOp::EvictCache {
                    sha256s,
                    all_unused,
                },
                timeout,
                RpcOptions::default(),
                |r| match r {
                    NodeRpcResult::EvictCache(res) => Ok(res),
                    other => Err(Box::new(other)),
                },
            )
            .await?;
        if !resp.evicted.is_empty() || resp.freed_bytes > 0 {
            let mut st = write_unpoison(&self.state);
            if let Some(cap) = st.capacity.as_mut() {
                cap.cached_images
                    .retain(|c| !resp.evicted.iter().any(|e| e.eq_ignore_ascii_case(c)));
                if let Some(used) = cap.cache_used_bytes.as_mut() {
                    *used = used.saturating_sub(resp.freed_bytes);
                }
            }
        }
        Ok(resp)
    }

    /// Download and cryptographically verify a target `lab-node` binary on the worker
    /// (`NodeRpcOp::StageUpdate`), streaming progress/logs and honoring cancellation via `opts`.
    pub async fn stage_update(
        &self,
        update_id: Uuid,
        target_version: impl Into<String>,
        retry_failed: bool,
        timeout: Duration,
        opts: RpcOptions<'_>,
    ) -> LabResult<StagedUpdateInfo> {
        self.call_expect(
            "stage_update",
            NodeRpcOp::StageUpdate {
                update_id,
                target_version: target_version.into(),
                retry_failed,
            },
            timeout,
            opts,
            |r| match r {
                NodeRpcResult::UpdateStaged(info) => Ok(info),
                other => Err(Box::new(other)),
            },
        )
        .await
    }

    /// Instruct the worker to atomically swap the verified staged binary and restart
    /// (`NodeRpcOp::ApplyUpdate`).
    pub async fn apply_update(
        &self,
        update_id: Uuid,
        target_version: impl Into<String>,
        expected_sha256: impl Into<String>,
        restart_delay_ms: u64,
        timeout: Duration,
    ) -> LabResult<ApplyUpdateAck> {
        self.call_expect(
            "apply_update",
            NodeRpcOp::ApplyUpdate {
                update_id,
                target_version: target_version.into(),
                expected_sha256: expected_sha256.into(),
                restart_delay_ms,
            },
            timeout,
            RpcOptions::default(),
            |r| match r {
                NodeRpcResult::UpdateApplying(ack) => Ok(ack),
                other => Err(Box::new(other)),
            },
        )
        .await
    }

    /// Confirm Level 2 controller health verification succeeded (`NodeRpcOp::ConfirmUpdate`).
    pub async fn confirm_update(&self, update_id: Uuid, timeout: Duration) -> LabResult<()> {
        self.call_expect(
            "confirm_update",
            NodeRpcOp::ConfirmUpdate { update_id },
            timeout,
            RpcOptions::default(),
            |r| match r {
                NodeRpcResult::Unit => Ok(()),
                other => Err(Box::new(other)),
            },
        )
        .await
    }

    /// Request immediate local rollback to `.lab-node.prev` (`NodeRpcOp::RollbackUpdate`).
    pub async fn rollback_update(
        &self,
        update_id: Uuid,
        reason: impl Into<String>,
        timeout: Duration,
    ) -> LabResult<()> {
        self.call_expect(
            "rollback_update",
            NodeRpcOp::RollbackUpdate {
                update_id,
                reason: reason.into(),
            },
            timeout,
            RpcOptions::default(),
            |r| match r {
                NodeRpcResult::Unit => Ok(()),
                other => Err(Box::new(other)),
            },
        )
        .await
    }

    /// Latest runtime capabilities reported by the node.
    pub fn capabilities(&self) -> NodeCapabilities {
        read_unpoison(&self.state).capabilities.clone()
    }

    /// Full live metadata snapshot for scheduler / `NodeRegistry` inspection.
    pub fn snapshot(&self) -> NodeSessionSnapshot {
        let (snap_base, streams) = {
            let s = read_unpoison(&self.state);
            let capacity = s.capacity.clone().map(|c| s.apply_policy_to_capacity(c));
            (
                NodeSessionSnapshot {
                    node_id: self.config.node_id.clone(),
                    node_name: s.name.clone(),
                    provider: s.provider,
                    arch: s.arch.clone(),
                    supported_os: s.supported_os.clone(),
                    status: s.status,
                    version: s.version.clone(),
                    protocol_version: s
                        .active
                        .as_ref()
                        .map(|a| a.protocol_version)
                        .or(s.protocol_version),
                    boot_id: s
                        .active
                        .as_ref()
                        .and_then(|a| a.boot_id.clone())
                        .or_else(|| s.boot_id.clone()),
                    target_triple: s
                        .active
                        .as_ref()
                        .and_then(|a| a.target_triple.clone())
                        .or_else(|| s.target_triple.clone()),
                    update_report: s
                        .active
                        .as_ref()
                        .and_then(|a| a.update_report.clone())
                        .or_else(|| s.update_report.clone()),
                    update_only: s.active.as_ref().map_or(s.update_only, |a| a.update_only),
                    last_seen_at: s.last_seen_at,
                    capacity,
                    capabilities: s.capabilities.clone(),
                    effective_max_vms: s.effective_max_vms,
                    transport: NodeTransportStats {
                        ws_rtt_ms: s.ws_rtt_ms,
                        connected_since: s.connected_since,
                        reconnect_count: s.reconnect_count,
                        active_streams: 0,
                    },
                },
                s.active.as_ref().map(|a| a.streams.clone()),
            )
        };
        let mut snap = snap_base;
        snap.transport.active_streams =
            streams.map_or(0, |m| u32::try_from(m.len()).unwrap_or(u32::MAX));
        snap
    }

    /// Public [`NodeInfo`] projection for `GET /api/nodes`.
    pub fn node_info(&self) -> NodeInfo {
        let (configured_memory_reserve_mib, configured_max_vms) = {
            let s = read_unpoison(&self.state);
            (s.configured_memory_reserve_mib, s.configured_max_vms)
        };
        let snap = self.snapshot();
        NodeInfo {
            id: snap.node_id,
            name: snap.node_name,
            provider: snap.provider.unwrap_or(ProviderKind::Libvirt),
            arch: snap.arch.unwrap_or_default(),
            supported_os: snap.supported_os,
            status: snap.status,
            draining: false,
            schedulable: true,
            memory_reserve_mib: configured_memory_reserve_mib,
            max_vms: snap.effective_max_vms.or(configured_max_vms),
            labels: Vec::new(),
            capabilities: snap.capabilities,
            version: snap.version,
            version_status: lab_core::NodeVersionStatus::UpToDate,
            last_seen_at: snap.last_seen_at,
            capacity: snap.capacity,
            transport: Some(snap.transport),
            update_policy: NodeUpdateOverride::Inherit,
            target_triple: snap.target_triple,
            update_hold_reason: None,
            update_state: None,
            target_version: None,
            active_update_job_id: None,
            last_update_at: None,
            last_update_error: None,
        }
    }

    /// Forcefully disconnect any active session (e.g. on node revocation).
    pub fn disconnect(&self, reason: &str) {
        let active = {
            let mut st = write_unpoison(&self.state);
            st.status = NodeStatus::Offline;
            st.update_only = false;
            st.connected_since = None;
            st.ws_rtt_ms = None;
            st.active.take()
        };
        if let Some(session) = active {
            session.fail_all(reason);
            self.emit_event(NodeSessionEvent::Disconnected {
                node_id: self.config.node_id.clone(),
                reason: reason.to_owned(),
            });
        }
    }

    /// Execute one RPC against the connected worker node.
    pub async fn call(&self, op: NodeRpcOp, timeout: Duration) -> LabResult<NodeRpcResult> {
        self.call_with_options(op, timeout, RpcOptions::default())
            .await
    }

    /// Execute one RPC with optional progress/log callbacks and cooperative cancellation.
    pub async fn call_with_options(
        &self,
        op: NodeRpcOp,
        timeout: Duration,
        opts: RpcOptions<'_>,
    ) -> LabResult<NodeRpcResult> {
        let session = self.active_session()?;
        if session.update_only && !op.allowed_in_update_only() {
            return Err(RpcError::unsupported(
                format!(
                    "Node '{}' is in update-only recovery mode and cannot execute '{}'",
                    self.config.node_id,
                    op.op_name()
                ),
                Some("Update this worker node to a compatible release first."),
            )
            .into_lab_error());
        }
        if self.is_quiescing() && !op.allowed_in_update_only() {
            return Err(LabError::conflict(
                "Node is restarting for an update",
                Some("Wait for the worker node update to finish and retry."),
            ));
        }
        let id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, mut reply_rx) = oneshot::channel();
        let (updates_tx, mut updates_rx) = if opts.on_progress.is_some() || opts.on_log.is_some() {
            let (tx, rx) = mpsc::channel(RPC_UPDATES_QUEUE_CAP);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let dropped_updates = Arc::new(AtomicU64::new(0));

        lock_unpoison(&session.pending_rpcs).insert(
            id,
            PendingRpc {
                reply_tx,
                updates_tx,
                dropped_updates: dropped_updates.clone(),
            },
        );
        let mut guard = PendingRpcGuard {
            id,
            pending_rpcs: session.pending_rpcs.clone(),
            control_tx: session.control_tx.clone(),
            armed: true,
        };

        let req = NodeMessage::RpcRequest {
            id,
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            op,
        };
        let text = match serde_json::to_string(&req) {
            Ok(t) => t,
            Err(e) => {
                guard.disarm();
                lock_unpoison(&session.pending_rpcs).remove(&id);
                return Err(LabError::backend(
                    format!("failed to encode node RPC: {e}"),
                    None,
                ));
            }
        };

        if session.control_tx.send(WsFrame::Text(text)).await.is_err() {
            guard.disarm();
            lock_unpoison(&session.pending_rpcs).remove(&id);
            return Err(self.offline_error());
        }

        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);

        let cancel_token = opts.cancel.clone();

        loop {
            tokio::select! {
                biased;
                maybe_update = async {
                    match updates_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(update) = maybe_update {
                        dispatch_rpc_update(&opts, update);
                    } else {
                        updates_rx = None;
                    }
                }
                res = &mut reply_rx => {
                    guard.disarm();
                    lock_unpoison(&session.pending_rpcs).remove(&id);
                    if let Some(rx) = updates_rx.as_mut() {
                        while let Ok(update) = rx.try_recv() {
                            dispatch_rpc_update(&opts, update);
                        }
                    }
                    let dropped = dropped_updates.load(Ordering::Relaxed);
                    if dropped > 0 {
                        tracing::warn!(
                            node_id = %self.config.node_id,
                            rpc_id = id,
                            dropped,
                            "dropped excess RPC progress/log updates because receiver queue was full"
                        );
                    }
                    return match res {
                        Ok(Ok(val)) => Ok(val),
                        Ok(Err(rpc_err)) => Err(rpc_err.into_lab_error()),
                        Err(_) => Err(LabError::backend(
                            format!("Node '{}' disconnected while running the request", self.config.node_id),
                            Some("Wait for the node to reconnect and try again."),
                        )),
                    };
                }
                () = async {
                    match cancel_token.as_ref() {
                        Some(tok) => tok.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => {
                    guard.disarm();
                    lock_unpoison(&session.pending_rpcs).remove(&id);
                    try_send_json(&session.control_tx, &NodeMessage::RpcCancel { id });
                    return Err(LabError::backend(
                        format!("Request on node '{}' was cancelled", self.config.node_id),
                        None,
                    ));
                }
                () = &mut deadline => {
                    guard.disarm();
                    lock_unpoison(&session.pending_rpcs).remove(&id);
                    try_send_json(&session.control_tx, &NodeMessage::RpcCancel { id });
                    return Err(LabError::backend(
                        format!(
                            "Node '{}' did not answer within {}s",
                            self.config.node_id,
                            timeout.as_secs().max(1)
                        ),
                        Some("Check that the worker node is online and its hypervisor is responsive."),
                    ));
                }
            }
        }
    }

    /// Open a credit-controlled multiplexed binary stream to the connected worker node.
    pub async fn open_stream(
        &self,
        target: StreamTarget,
        open_timeout: Duration,
    ) -> LabResult<OpenedStream> {
        let session = self.active_session()?;
        if session.update_only {
            return Err(RpcError::unsupported(
                format!(
                    "Node '{}' is in update-only recovery mode and cannot open streams",
                    self.config.node_id
                ),
                Some("Update this worker node to a compatible release first."),
            )
            .into_lab_error());
        }
        if self.is_quiescing() {
            return Err(LabError::conflict(
                "Node is restarting for an update",
                Some("Wait for the worker node update to finish and retry."),
            ));
        }
        let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
        let credit_window = session.credit_window.max(1);
        let reg = session.streams.register(stream_id, credit_window, true);
        let ready_rx = reg.ready_rx.unwrap_or_else(|| {
            let (_tx, rx) = oneshot::channel();
            rx
        });
        let events_rx = reg.events_rx;
        let send_credits = reg.send_credits;
        let inbound_queued = reg.inbound_queued;
        let mut guard = OpeningStreamGuard {
            stream_id,
            streams: session.streams.clone(),
            control_tx: session.control_tx.clone(),
            armed: true,
        };

        let open_msg = NodeMessage::StreamOpen { stream_id, target };
        let text = match serde_json::to_string(&open_msg) {
            Ok(t) => t,
            Err(e) => {
                guard.disarm();
                let _ = session.streams.remove_and_close(stream_id);
                return Err(LabError::backend(
                    format!("failed to encode StreamOpen: {e}"),
                    None,
                ));
            }
        };

        if session.control_tx.send(WsFrame::Text(text)).await.is_err() {
            guard.disarm();
            let _ = session.streams.remove_and_close(stream_id);
            return Err(self.offline_error());
        }

        match tokio::time::timeout(open_timeout, ready_rx).await {
            Ok(Ok(Ok(()))) => {
                guard.disarm();
                let closer = Arc::new(StreamCloseGuard {
                    stream_id,
                    control_tx: session.control_tx.clone(),
                    data_tx: session.data_tx.clone(),
                    streams: session.streams,
                    closed: AtomicBool::new(false),
                });
                Ok(OpenedStream {
                    writer: StreamWriter {
                        stream_id,
                        node_id: self.config.node_id.clone(),
                        data_tx: session.data_tx,
                        send_credits,
                        credit_window,
                        closer: closer.clone(),
                    },
                    reader: StreamReader {
                        stream_id,
                        control_tx: session.control_tx,
                        events_rx,
                        inbound_queued,
                        credit_window,
                        unacked_rx_bytes: 0,
                        _closer: closer,
                    },
                })
            }
            Ok(Ok(Err(rpc_err))) => {
                guard.disarm();
                let _ = session.streams.remove_and_close(stream_id);
                Err(rpc_err.into_lab_error())
            }
            Ok(Err(_)) => {
                guard.disarm();
                let _ = session.streams.remove_and_close(stream_id);
                Err(self.offline_error())
            }
            Err(_) => {
                guard.disarm();
                let _ = session.streams.remove_and_close(stream_id);
                try_send_json(
                    &session.control_tx,
                    &NodeMessage::StreamClose {
                        stream_id,
                        bytes_transferred: None,
                        error: Some(RpcError::timeout("Stream open timed out", None)),
                    },
                );
                Err(LabError::backend(
                    format!("Timed out opening stream to node '{}'", self.config.node_id),
                    Some("Check that the worker node is online and retry."),
                ))
            }
        }
    }

    /// Run a full WebSocket session lifecycle for an authenticated worker node.
    ///
    /// Performs the Protocol v2 `Hello` / `Welcome` handshake, validates identity and provider,
    /// atomically replaces any prior session for this node, runs prioritized control-over-data
    /// outbound framing with a non-blocking inbound reader, and enforces the liveness watchdog.
    pub async fn accept_session<S, E>(
        &self,
        ws: S,
        shutdown: CancellationToken,
    ) -> Result<(), String>
    where
        S: Stream<Item = Result<WsFrame, E>> + Sink<WsFrame, Error = E> + Unpin + Send,
        E: Display + Send,
    {
        let (mut ws_sink, mut ws_stream) = ws.split();

        // 1. Wait for Hello handshake (15s bound so idle un-handshaked sockets cannot linger).
        let hello =
            match read_handshake_text(&mut ws_sink, &mut ws_stream, HANDSHAKE_TIMEOUT, "Hello")
                .await
            {
                Ok(text) => serde_json::from_str::<NodeMessage>(&text)
                    .map_err(|e| format!("invalid Hello JSON: {e}"))?,
                Err(HandshakeReadError::Protocol(e)) => return Err(e),
                Err(HandshakeReadError::Timeout) => {
                    let _ = ws_sink
                        .send(WsFrame::Close(Some("handshake timeout".into())))
                        .await;
                    return Err("Hello handshake timed out".to_owned());
                }
            };

        let NodeMessage::Hello {
            protocol_version,
            node_id,
            node_name,
            node_version,
            provider,
            arch,
            supported_os,
            capabilities,
            capacity,
            target_triple,
            boot_id,
            min_protocol_version,
            max_protocol_version,
            update_report,
        } = hello
        else {
            let _ = ws_sink
                .send(WsFrame::Close(Some("expected Hello".into())))
                .await;
            return Err("first message was not Hello".to_owned());
        };

        let worker_min = min_protocol_version.unwrap_or(protocol_version);
        let worker_max = max_protocol_version.unwrap_or(protocol_version);
        if worker_min > worker_max {
            let reason =
                format!("invalid protocol version range: min={worker_min} > max={worker_max}");
            let _ = ws_sink.send(WsFrame::Close(Some(reason.clone()))).await;
            return Err(reason);
        }
        let negotiated_protocol = PROTOCOL_VERSION.min(worker_max);
        if negotiated_protocol < MIN_UPDATE_PROTOCOL_VERSION || negotiated_protocol < worker_min {
            let _ = ws_sink
                .send(WsFrame::Close(Some(format!(
                    "protocol version mismatch: expected {MIN_UPDATE_PROTOCOL_VERSION}..={PROTOCOL_VERSION}, got {protocol_version}"
                ))))
                .await;
            return Err(format!(
                "unsupported protocol version {protocol_version} (supported {MIN_UPDATE_PROTOCOL_VERSION}..={PROTOCOL_VERSION})"
            ));
        }

        // §3.1: Hello.node_id MUST match the authenticated node_id.
        if node_id != self.config.node_id {
            let _ = ws_sink
                .send(WsFrame::Close(Some("node_id mismatch".into())))
                .await;
            return Err(format!(
                "node_id {node_id:?} does not match authenticated {:?}",
                self.config.node_id
            ));
        }

        // §3.1: Hello.provider MUST match expected DB provider when configured.
        if let Some(expected) = self.config.expected_provider
            && provider != expected
        {
            let _ = ws_sink
                .send(WsFrame::Close(Some("provider mismatch".into())))
                .await;
            return Err(format!(
                "provider {provider:?} does not match expected {expected:?}"
            ));
        }

        let ctx = HandshakeContext {
            node_version: &node_version,
            negotiated_protocol_version: negotiated_protocol,
            capabilities: &capabilities,
            target_triple: target_triple.as_deref(),
        };
        let decision = match &self.config.handshake_policy {
            Some(policy) => policy(&ctx),
            None => {
                if negotiated_protocol < PROTOCOL_VERSION {
                    if capabilities.remote_update {
                        HandshakeDecision::UpdateOnly
                    } else {
                        HandshakeDecision::Reject(format!(
                            "protocol version mismatch: expected {PROTOCOL_VERSION}, got {protocol_version}"
                        ))
                    }
                } else {
                    HandshakeDecision::Normal
                }
            }
        };
        let update_only = match decision {
            HandshakeDecision::Normal if negotiated_protocol < PROTOCOL_VERSION => {
                if capabilities.remote_update {
                    true
                } else {
                    let reason = format!(
                        "protocol version {negotiated_protocol} requires update_only recovery"
                    );
                    let _ = ws_sink.send(WsFrame::Close(Some(reason.clone()))).await;
                    return Err(reason);
                }
            }
            HandshakeDecision::Normal => false,
            HandshakeDecision::UpdateOnly => true,
            HandshakeDecision::Reject(reason) => {
                let _ = ws_sink.send(WsFrame::Close(Some(reason.clone()))).await;
                return Err(reason);
            }
        };

        let (effective_reserve, effective_max_vms) = {
            let st = read_unpoison(&self.state);
            (st.configured_memory_reserve_mib, st.configured_max_vms)
        };

        // 2. Send Welcome before activating session.
        let welcome = NodeMessage::Welcome {
            protocol_version: negotiated_protocol,
            labd_instance_id: self.config.labd_instance_id.clone(),
            effective_max_vms,
            memory_reserve_mib: effective_reserve,
            artifact_chunk_bytes: self.config.artifact_chunk_bytes,
            artifact_storage_origin: self.config.artifact_storage_origin.clone(),
            controller_version: self.config.controller_version.clone(),
            update_only,
        };
        let welcome_json =
            serde_json::to_string(&welcome).map_err(|e| format!("encode Welcome: {e}"))?;
        ws_sink
            .send(WsFrame::Text(welcome_json))
            .await
            .map_err(|e| format!("send Welcome: {e}"))?;

        // 3. Register active session, atomically replacing any previous stale session.
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let (control_tx, mut control_rx) = mpsc::channel::<WsFrame>(CONTROL_QUEUE_CAP);
        let (data_tx, mut data_rx) = mpsc::channel::<WsFrame>(DATA_QUEUE_CAP);
        let credit_window = self.config.stream_credit_window.max(1);
        let session = ActiveSession {
            session_id,
            protocol_version: negotiated_protocol,
            boot_id: boot_id.clone(),
            target_triple: target_triple.clone(),
            update_report: update_report.clone(),
            update_only,
            control_tx: control_tx.clone(),
            data_tx,
            pending_rpcs: Arc::new(Mutex::new(HashMap::new())),
            streams: MuxStreamTable::new(),
            cancel: CancellationToken::new(),
            credit_window,
        };

        let (replaced, initial_cap, initial_transport) = {
            let mut st = write_unpoison(&self.state);
            let now = OffsetDateTime::now_utc();
            if !node_name.trim().is_empty() {
                node_name.trim().clone_into(&mut st.name);
            }
            st.provider = Some(provider);
            st.arch = Some(arch);
            st.supported_os = supported_os;
            st.status = NodeStatus::Online;
            st.version = Some(node_version.clone());
            st.protocol_version = Some(negotiated_protocol);
            st.boot_id.clone_from(&boot_id);
            if target_triple.is_some() {
                st.target_triple.clone_from(&target_triple);
            }
            st.update_report.clone_from(&update_report);
            st.update_only = update_only;
            st.last_seen_at = Some(now);
            st.connected_since = Some(now);
            st.ws_rtt_ms = None;
            if st.has_ever_connected {
                st.reconnect_count = st.reconnect_count.saturating_add(1);
            } else {
                st.has_ever_connected = true;
            }
            st.capacity = Some(capacity.clone());
            st.capabilities = capabilities;
            st.effective_max_vms = effective_max_vms;
            let reported_cap = st.apply_policy_to_capacity(capacity);
            let transport = NodeTransportStats {
                ws_rtt_ms: st.ws_rtt_ms,
                connected_since: st.connected_since,
                reconnect_count: st.reconnect_count,
                active_streams: 0,
            };
            (st.active.replace(session.clone()), reported_cap, transport)
        };
        if let Some(old) = replaced {
            tracing::info!(
                node_id = %self.config.node_id,
                old_session = old.session_id,
                new_session = session_id,
                "replacing previous worker node session"
            );
            old.fail_all("Worker node reconnected on a new session");
        }
        self.emit_event(NodeSessionEvent::Connected {
            node_id: self.config.node_id.clone(),
            capacity: initial_cap,
            transport: initial_transport,
            protocol_version: negotiated_protocol,
            boot_id,
            target_triple,
            update_report,
            update_only,
        });
        tracing::info!(
            node_id = %self.config.node_id,
            ?provider,
            version = %node_version,
            protocol_version = negotiated_protocol,
            update_only,
            session_id,
            "worker node connected"
        );

        // 4. Priority control lane writer + non-blocking reader + liveness watchdog.
        let liveness = self.config.liveness_timeout;
        let writer_fut = async {
            match run_priority_writer(&mut ws_sink, &mut control_rx, &mut data_rx, false).await {
                WriterExit::CleanClose => "closed".to_owned(),
                WriterExit::Error(reason) => reason,
            }
        };

        let reader_fut = async {
            let mut last_activity = Instant::now();
            let tick = (liveness / 3).max(Duration::from_millis(50));
            let mut liveness_timer =
                tokio::time::interval_at(tokio::time::Instant::now() + tick, tick);
            liveness_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut ping_seq: u64 = 0;
            let mut pending_ping: Option<(u64, Instant)> = None;

            loop {
                tokio::select! {
                    () = shutdown.cancelled() => {
                        break ("server shutting down".to_owned(), Some("server shutting down".to_owned()));
                    }
                    () = session.cancel.cancelled() => {
                        break ("replaced by newer session".to_owned(), Some("replaced by newer session".to_owned()));
                    }
                    _ = liveness_timer.tick() => {
                        if last_activity.elapsed() >= liveness {
                            break (
                                format!("liveness timeout ({}s without frames)", liveness.as_secs()),
                                Some("liveness timeout".to_owned()),
                            );
                        }
                        // Send a tagged Ping to measure WebSocket RTT without blocking reader_fut.
                        if pending_ping.is_none_or(|(_, sent_at)| sent_at.elapsed() >= tick) {
                            ping_seq = ping_seq.wrapping_add(1);
                            let payload = Bytes::copy_from_slice(&ping_seq.to_be_bytes());
                            if control_tx.try_send(WsFrame::Ping(payload)).is_ok() {
                                pending_ping = Some((ping_seq, Instant::now()));
                            }
                        }
                    }
                    incoming = ws_stream.next() => {
                        match incoming {
                            Some(Ok(frame)) => {
                                last_activity = Instant::now();
                                self.touch_last_seen(session_id);
                                match frame {
                                    WsFrame::Text(text) => {
                                        self.handle_text(&session, session_id, &text);
                                    }
                                    WsFrame::Binary(bytes) => {
                                        self.handle_binary(&session, &bytes);
                                    }
                                    WsFrame::Ping(payload) => {
                                        // Never await send() inline in reader_fut (§3.1).
                                        match control_tx.try_send(WsFrame::Pong(payload)) {
                                            Ok(()) => {}
                                            Err(mpsc::error::TrySendError::Full(_)) => {
                                                tracing::warn!(
                                                    node_id = %self.config.node_id,
                                                    "outbound control queue full; dropping Pong reply to avoid reader stall"
                                                );
                                            }
                                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                                break ("outbound pong channel closed".to_owned(), None);
                                            }
                                        }
                                    }
                                    WsFrame::Pong(payload) => {
                                        if let Some((expected_seq, sent_at)) = pending_ping
                                            && payload.len() == 8
                                            && payload.as_ref() == expected_seq.to_be_bytes()
                                        {
                                            let rtt_ms = u64::try_from(sent_at.elapsed().as_millis())
                                                .unwrap_or(u64::MAX);
                                            pending_ping = None;
                                            self.record_rtt(session_id, rtt_ms);
                                        }
                                    }
                                    WsFrame::Close(reason) => {
                                        break (
                                            format!(
                                                "peer closed connection ({})",
                                                reason.unwrap_or_else(|| "normal".into())
                                            ),
                                            None,
                                        );
                                    }
                                }
                            }
                            Some(Err(e)) => {
                                break (format!("inbound read error: {e}"), None);
                            }
                            None => {
                                break ("WebSocket stream ended".to_owned(), None);
                            }
                        }
                    }
                }
            }
        };

        let (disconnect_reason, close_notice) = tokio::select! {
            reason = writer_fut => (reason, None),
            res = reader_fut => res,
        };

        if let Some(reason) = close_notice {
            const CLOSE_SEND_TIMEOUT: Duration = Duration::from_secs(2);
            let _ = tokio::time::timeout(
                CLOSE_SEND_TIMEOUT,
                ws_sink.send(WsFrame::Close(Some(reason))),
            )
            .await;
        }

        // 5. Clean teardown without clobbering a newer replacement session.
        session.fail_all(&format!(
            "Node '{}' disconnected: {disconnect_reason}",
            self.config.node_id
        ));
        let transitioned_offline = {
            let mut st = write_unpoison(&self.state);
            if st
                .active
                .as_ref()
                .is_some_and(|a| a.session_id == session_id)
            {
                st.active = None;
                st.status = NodeStatus::Offline;
                st.update_only = false;
                st.connected_since = None;
                st.ws_rtt_ms = None;
                tracing::warn!(
                    node_id = %self.config.node_id,
                    session_id,
                    reason = %disconnect_reason,
                    "worker node offline"
                );
                true
            } else {
                false
            }
        };
        if transitioned_offline {
            self.emit_event(NodeSessionEvent::Disconnected {
                node_id: self.config.node_id.clone(),
                reason: disconnect_reason,
            });
        }
        Ok(())
    }

    fn active_session(&self) -> LabResult<ActiveSession> {
        let s = read_unpoison(&self.state);
        s.active.clone().ok_or_else(|| self.offline_error())
    }

    fn offline_error(&self) -> LabError {
        offline_error(&self.config.node_id)
    }

    fn touch_last_seen(&self, session_id: u64) {
        let mut s = write_unpoison(&self.state);
        if s.active
            .as_ref()
            .is_some_and(|a| a.session_id == session_id)
        {
            s.last_seen_at = Some(OffsetDateTime::now_utc());
        }
    }

    fn record_rtt(&self, session_id: u64, rtt_ms: u64) {
        let mut s = write_unpoison(&self.state);
        if s.active
            .as_ref()
            .is_some_and(|a| a.session_id == session_id)
        {
            s.ws_rtt_ms = Some(rtt_ms);
        }
    }

    /// Synchronous, non-blocking inbound text frame handler called from `reader_fut`.
    fn handle_text(&self, session: &ActiveSession, session_id: u64, text: &str) {
        let msg = match serde_json::from_str::<NodeMessage>(text) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(node_id = %self.config.node_id, error = %e, "ignoring malformed node message");
                return;
            }
        };
        match msg {
            NodeMessage::Heartbeat {
                capacity,
                capabilities,
            } => {
                let emitted = {
                    let mut st = write_unpoison(&self.state);
                    if st
                        .active
                        .as_ref()
                        .is_some_and(|a| a.session_id == session_id)
                    {
                        st.capacity = Some(capacity.clone());
                        st.capabilities = capabilities;
                        st.last_seen_at = Some(OffsetDateTime::now_utc());
                        let reported_cap = st.apply_policy_to_capacity(capacity);
                        Some((
                            reported_cap,
                            NodeTransportStats {
                                ws_rtt_ms: st.ws_rtt_ms,
                                connected_since: st.connected_since,
                                reconnect_count: st.reconnect_count,
                                active_streams: 0,
                            },
                        ))
                    } else {
                        None
                    }
                };
                if let Some((reported_cap, mut transport)) = emitted {
                    transport.active_streams =
                        u32::try_from(session.streams.len()).unwrap_or(u32::MAX);
                    self.emit_event(NodeSessionEvent::Heartbeat {
                        node_id: self.config.node_id.clone(),
                        capacity: reported_cap,
                        transport,
                    });
                }
            }
            NodeMessage::RpcProgress { id, progress } => {
                let target = lock_unpoison(&session.pending_rpcs).get(&id).and_then(|p| {
                    p.updates_tx
                        .clone()
                        .map(|tx| (tx, p.dropped_updates.clone()))
                });
                if let Some((tx, dropped)) = target
                    && let Err(mpsc::error::TrySendError::Full(_)) =
                        tx.try_send(RpcUpdate::Progress(progress.clamp(0.0, 1.0)))
                {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    self.dropped_rpc_updates.fetch_add(1, Ordering::Relaxed);
                }
            }
            NodeMessage::RpcLog { id, message } => {
                let target = lock_unpoison(&session.pending_rpcs).get(&id).and_then(|p| {
                    p.updates_tx
                        .clone()
                        .map(|tx| (tx, p.dropped_updates.clone()))
                });
                if let Some((tx, dropped)) = target
                    && let Err(mpsc::error::TrySendError::Full(_)) =
                        tx.try_send(RpcUpdate::Log(message))
                {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    self.dropped_rpc_updates.fetch_add(1, Ordering::Relaxed);
                }
            }
            NodeMessage::RpcResponse { id, result } => {
                if let Some(pending) = lock_unpoison(&session.pending_rpcs).remove(&id) {
                    let _ = pending.reply_tx.send(result);
                }
            }
            NodeMessage::StreamReady { stream_id } => session.streams.on_ready(stream_id),
            NodeMessage::StreamCredit { stream_id, bytes } => {
                session
                    .streams
                    .on_credit(stream_id, bytes, session.credit_window);
            }
            NodeMessage::StreamFin { stream_id } => session.streams.on_fin(stream_id),
            NodeMessage::StreamClose {
                stream_id,
                bytes_transferred,
                error,
            } => session
                .streams
                .on_close(stream_id, bytes_transferred, error),
            other => {
                tracing::debug!(node_id = %self.config.node_id, ?other, "ignoring unexpected message from node");
            }
        }
    }

    /// Synchronous, non-blocking zero-copy binary frame router enforcing per-stream credit bounds.
    fn handle_binary(&self, session: &ActiveSession, bytes: &Bytes) {
        if let Some(stream_id) = session.streams.route_binary(
            bytes,
            session.credit_window,
            &session.control_tx,
            "Peer exceeded per-stream credit window",
        ) {
            tracing::warn!(
                node_id = %self.config.node_id,
                stream_id,
                "closing stream that exceeded per-stream credit window"
            );
        }
    }
}

struct StreamCloseGuard {
    stream_id: u32,
    control_tx: mpsc::Sender<WsFrame>,
    data_tx: mpsc::Sender<WsFrame>,
    streams: MuxStreamTable,
    closed: AtomicBool,
}

impl StreamCloseGuard {
    async fn close(&self, error: Option<RpcError>) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.streams.remove_and_close(self.stream_id);
        let lane = if error.is_some() {
            &self.control_tx
        } else {
            &self.data_tx
        };
        let _ = tokio::time::timeout(
            STREAM_CLOSE_SEND_TIMEOUT,
            send_stream_close(lane, self.stream_id, None, error),
        )
        .await;
    }
}

impl Drop for StreamCloseGuard {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.streams.remove_and_close(self.stream_id);
            try_send_json(
                &self.control_tx,
                &NodeMessage::StreamClose {
                    stream_id: self.stream_id,
                    bytes_transferred: None,
                    error: None,
                },
            );
        }
    }
}

/// Outbound write half of a split [`OpenedStream`].
pub struct StreamWriter {
    stream_id: u32,
    node_id: String,
    data_tx: mpsc::Sender<WsFrame>,
    send_credits: Arc<Semaphore>,
    credit_window: u32,
    closer: Arc<StreamCloseGuard>,
}

impl StreamWriter {
    /// Stream identifier carried in binary frames.
    pub const fn id(&self) -> u32 {
        self.stream_id
    }

    /// Remaining outbound send credit currently available without waiting for peer replenishment.
    pub fn available_send_credits(&self) -> usize {
        self.send_credits.available_permits()
    }

    /// Send a raw binary chunk, splitting to `<= min(MAX_STREAM_CHUNK_BYTES, credit_window)` and
    /// waiting on per-stream credits so bulk streams never saturate the shared WebSocket.
    ///
    /// Cancel-safe with respect to send credits: permits are only consumed once `data_tx` has
    /// reserved capacity for the frame.
    pub async fn send_chunk(&self, data: &[u8]) -> LabResult<()> {
        send_credited_chunk(
            self.stream_id,
            data,
            &self.send_credits,
            self.credit_window,
            &self.data_tx,
            None,
        )
        .await
        .map_err(|_| offline_error(&self.node_id))
    }

    /// Send a half-close (`StreamFin`) indicating `labd` has finished writing.
    ///
    /// Sent on the data lane so it cannot overtake preceding binary chunks for this stream.
    pub async fn send_fin(&self) -> LabResult<()> {
        send_json(
            &self.data_tx,
            &NodeMessage::StreamFin {
                stream_id: self.stream_id,
            },
        )
        .await
        .map_err(|_| offline_error(&self.node_id))
    }

    /// Explicitly close the stream and notify the worker node.
    pub async fn close(self, error: Option<RpcError>) {
        self.closer.close(error).await;
    }
}

/// Inbound read half of a split [`OpenedStream`].
pub struct StreamReader {
    stream_id: u32,
    control_tx: mpsc::Sender<WsFrame>,
    events_rx: mpsc::UnboundedReceiver<StreamEvent>,
    inbound_queued: Arc<AtomicU64>,
    credit_window: u32,
    unacked_rx_bytes: u64,
    _closer: Arc<StreamCloseGuard>,
}

impl StreamReader {
    /// Stream identifier carried in binary frames.
    pub const fn id(&self) -> u32 {
        self.stream_id
    }

    /// Receive the next [`StreamEvent`] from the worker node (`None` once closed), automatically
    /// replenishing peer send credits via [`NodeMessage::StreamCredit`] as data is drained.
    ///
    /// Cancel-safe: pending credit flushes happen before popping from `events_rx` (reserving
    /// `control_tx` capacity before decrementing `unacked_rx_bytes`), and post-pop flushes use
    /// non-blocking `try_reserve` so dropping the future inside `tokio::select!` never loses data
    /// or credits.
    pub async fn recv(&mut self) -> Option<StreamEvent> {
        let threshold = (u64::from(self.credit_window) / 4).max(1);
        if self.unacked_rx_bytes >= threshold {
            let _ = flush_rx_credits(
                self.stream_id,
                &mut self.unacked_rx_bytes,
                &self.control_tx,
                None,
            )
            .await;
        }
        let ev = self.events_rx.recv().await?;
        if let StreamEvent::Data(ref bytes) = ev {
            let n = bytes.len() as u64;
            saturating_sub_atomic(&self.inbound_queued, n);
            self.unacked_rx_bytes = self.unacked_rx_bytes.saturating_add(n);
            if self.unacked_rx_bytes >= threshold {
                try_flush_rx_credits(self.stream_id, &mut self.unacked_rx_bytes, &self.control_tx);
            }
        }
        Some(ev)
    }
}

/// Handle to an open bidirectional credit-controlled binary stream between `labd` and a worker.
pub struct OpenedStream {
    writer: StreamWriter,
    reader: StreamReader,
}

impl OpenedStream {
    /// Split into independent [`StreamWriter`] and [`StreamReader`] halves so bidirectional
    /// pumps can send and drain concurrently without credit-window deadlock.
    pub fn split(self) -> (StreamWriter, StreamReader) {
        (self.writer, self.reader)
    }

    /// Stream identifier carried in binary frames.
    pub const fn id(&self) -> u32 {
        self.writer.id()
    }

    /// Remaining outbound send credit currently available without waiting for peer replenishment.
    pub fn available_send_credits(&self) -> usize {
        self.writer.available_send_credits()
    }

    /// Send a raw binary chunk, splitting to `<= min(MAX_STREAM_CHUNK_BYTES, credit_window)` and
    /// waiting on per-stream credits so bulk streams never saturate the shared WebSocket.
    pub async fn send_chunk(&self, data: &[u8]) -> LabResult<()> {
        self.writer.send_chunk(data).await
    }

    /// Send a half-close (`StreamFin`) indicating `labd` has finished writing.
    ///
    /// Sent on the data lane so it cannot overtake preceding binary chunks for this stream.
    pub async fn send_fin(&self) -> LabResult<()> {
        self.writer.send_fin().await
    }

    /// Receive the next [`StreamEvent`] from the worker node (`None` once closed), automatically
    /// replenishing peer send credits via [`NodeMessage::StreamCredit`] as data is drained.
    pub async fn recv(&mut self) -> Option<StreamEvent> {
        self.reader.recv().await
    }

    /// Explicitly close the stream and notify the worker node.
    ///
    /// Clean closes (`error.is_none()`) travel on the data lane to preserve ordering after any
    /// preceding binary chunks; error/abortive closes travel on the high-priority control lane.
    pub async fn close(self, error: Option<RpcError>) {
        self.writer.close(error).await;
    }
}

fn dispatch_rpc_update(opts: &RpcOptions<'_>, update: RpcUpdate) {
    match update {
        RpcUpdate::Progress(p) => {
            if let Some(cb) = opts.on_progress {
                cb(p);
            }
        }
        RpcUpdate::Log(line) => {
            if let Some(cb) = opts.on_log {
                cb(&line);
            }
        }
    }
}

pub(crate) fn offline_error(node_id: &str) -> LabError {
    LabError::backend(
        format!("Node '{node_id}' is offline"),
        Some("Ensure lab-node is running on the worker host and wait for it to reconnect."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_node_proto::mux::{ChannelWs, channel_ws_pair};

    fn make_active_session(
        control_cap: usize,
        data_cap: usize,
        credit_window: u32,
    ) -> (
        NodeSession,
        ActiveSession,
        mpsc::Receiver<WsFrame>,
        mpsc::Receiver<WsFrame>,
    ) {
        let cfg = NodeSessionConfig::new("node-1", "Node 1", "inst-1")
            .with_stream_credit_window(credit_window);
        let ns = NodeSession::new(cfg);
        let (control_tx, control_rx) = mpsc::channel(control_cap);
        let (data_tx, data_rx) = mpsc::channel(data_cap);
        let active = ActiveSession {
            session_id: 1,
            protocol_version: PROTOCOL_VERSION,
            boot_id: Some("boot-test".into()),
            target_triple: Some("x86_64-unknown-linux-gnu".into()),
            update_report: None,
            update_only: false,
            control_tx,
            data_tx,
            pending_rpcs: Arc::new(Mutex::new(HashMap::new())),
            streams: MuxStreamTable::new(),
            cancel: CancellationToken::new(),
            credit_window,
        };
        {
            let mut st = write_unpoison(&ns.state);
            st.status = NodeStatus::Online;
            st.active = Some(active.clone());
        }
        (ns, active, control_rx, data_rx)
    }

    async fn recv_msg(rx: &mut mpsc::Receiver<WsFrame>) -> NodeMessage {
        let WsFrame::Text(txt) = rx.recv().await.unwrap() else {
            panic!("expected Text frame");
        };
        serde_json::from_str(&txt).unwrap()
    }

    async fn recv_rpc_req(rx: &mut mpsc::Receiver<WsFrame>) -> (u64, NodeRpcOp) {
        match recv_msg(rx).await {
            NodeMessage::RpcRequest { id, op, .. } => (id, op),
            other => panic!("expected RpcRequest, got {other:?}"),
        }
    }

    fn reply_rpc(active: &ActiveSession, id: u64, res: NodeRpcResult) {
        let slot = lock_unpoison(&active.pending_rpcs).remove(&id).unwrap();
        let _ = slot.reply_tx.send(Ok(res));
    }

    async fn send_ws_msg(ws: &mut ChannelWs, msg: &NodeMessage) {
        ws.send(WsFrame::Text(serde_json::to_string(msg).unwrap()))
            .await
            .unwrap();
    }

    async fn recv_ws_msg(ws: &mut ChannelWs) -> NodeMessage {
        let WsFrame::Text(txt) = ws.next().await.unwrap().unwrap() else {
            panic!("expected Text frame");
        };
        serde_json::from_str(&txt).unwrap()
    }

    fn sample_hello(
        node_id: &str,
        node_name: &str,
        node_version: &str,
        boot_id: &str,
        capabilities: NodeCapabilities,
        capacity: NodeCapacity,
        update_report: Option<WorkerUpdateBootReport>,
    ) -> NodeMessage {
        NodeMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            node_id: node_id.into(),
            node_name: node_name.into(),
            node_version: node_version.into(),
            provider: ProviderKind::Libvirt,
            arch: "x86_64".into(),
            supported_os: vec![OsFamily::Linux],
            capabilities,
            capacity,
            target_triple: Some("x86_64-unknown-linux-gnu".into()),
            boot_id: Some(boot_id.into()),
            min_protocol_version: Some(MIN_UPDATE_PROTOCOL_VERSION),
            max_protocol_version: Some(PROTOCOL_VERSION),
            update_report,
        }
    }

    async fn respond_ws_rpc(
        cli_ws: &mut ChannelWs,
        check: impl FnOnce(&NodeRpcOp),
        result: NodeRpcResult,
    ) {
        let NodeMessage::RpcRequest { id, op, .. } = recv_ws_msg(cli_ws).await else {
            panic!("expected RpcRequest");
        };
        check(&op);
        send_ws_msg(
            cli_ws,
            &NodeMessage::RpcResponse {
                id,
                result: Ok(result),
            },
        )
        .await;
    }

    #[tokio::test]
    async fn opened_stream_recv_is_cancel_safe_when_control_tx_full() {
        let (ns, active, mut control_rx, _data_rx) = make_active_session(1, 4, 16);
        active
            .control_tx
            .try_send(WsFrame::Text("filler".into()))
            .unwrap();

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let inbound_queued = Arc::new(AtomicU64::new(0));
        let closer = Arc::new(StreamCloseGuard {
            stream_id: 7,
            control_tx: active.control_tx.clone(),
            data_tx: active.data_tx.clone(),
            streams: active.streams.clone(),
            closed: AtomicBool::new(false),
        });
        let mut reader = StreamReader {
            stream_id: 7,
            control_tx: active.control_tx.clone(),
            events_rx,
            inbound_queued: inbound_queued.clone(),
            credit_window: 16,
            unacked_rx_bytes: 0,
            _closer: closer,
        };

        inbound_queued.fetch_add(16, Ordering::AcqRel);
        events_tx
            .send(StreamEvent::Data(Bytes::from_static(b"12345678")))
            .unwrap();
        events_tx
            .send(StreamEvent::Data(Bytes::from_static(b"abcdefgh")))
            .unwrap();

        let StreamEvent::Data(first) = reader.recv().await.unwrap() else {
            panic!("expected Data");
        };
        assert_eq!(&first[..], b"12345678");
        assert_eq!(reader.unacked_rx_bytes, 8);

        tokio::select! {
            biased;
            _ = reader.recv() => panic!("recv should have blocked on full control_tx"),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(reader.unacked_rx_bytes, 8);

        let _ = control_rx.recv().await.unwrap();
        let StreamEvent::Data(second) = reader.recv().await.unwrap() else {
            panic!("expected Data");
        };
        assert_eq!(&second[..], b"abcdefgh");
        assert!(matches!(
            recv_msg(&mut control_rx).await,
            NodeMessage::StreamCredit {
                stream_id: 7,
                bytes: 8
            }
        ));
        let _ = ns;
    }

    #[tokio::test]
    async fn zero_byte_frames_duplicate_fin_and_rpc_update_flood_are_bounded() {
        let (ns, active, _control_rx, _data_rx) = make_active_session(16, 16, 64);
        let mut events_rx = active.streams.register(9, 64, false).events_rx;

        let zero_frame = lab_node_proto::encode_stream_frame(9, &[]);
        for _ in 0..10_000 {
            ns.handle_binary(&active, &zero_frame);
        }
        assert!(events_rx.try_recv().is_err());

        let fin_json = serde_json::to_string(&NodeMessage::StreamFin { stream_id: 9 }).unwrap();
        for _ in 0..1_000 {
            ns.handle_text(&active, 1, &fin_json);
        }
        assert!(matches!(events_rx.try_recv(), Ok(StreamEvent::Fin)));
        assert!(events_rx.try_recv().is_err());

        let (reply_tx, _reply_rx) = oneshot::channel();
        let (updates_tx, mut updates_rx) = mpsc::channel(RPC_UPDATES_QUEUE_CAP);
        let dropped = Arc::new(AtomicU64::new(0));
        lock_unpoison(&active.pending_rpcs).insert(
            42,
            PendingRpc {
                reply_tx,
                updates_tx: Some(updates_tx),
                dropped_updates: dropped.clone(),
            },
        );
        let log_json = serde_json::to_string(&NodeMessage::RpcLog {
            id: 42,
            message: "spam".into(),
        })
        .unwrap();
        for _ in 0..2_000 {
            ns.handle_text(&active, 1, &log_json);
        }
        let drained = std::iter::from_fn(|| updates_rx.try_recv().ok()).count();
        assert_eq!(drained, RPC_UPDATES_QUEUE_CAP);
        let expected_dropped = (2_000 - RPC_UPDATES_QUEUE_CAP) as u64;
        assert_eq!(dropped.load(Ordering::Relaxed), expected_dropped);
        assert_eq!(ns.dropped_rpc_updates(), expected_dropped);
    }

    #[tokio::test]
    async fn dropped_rpc_and_open_stream_futures_clean_maps_and_notify_worker() {
        let (ns, active, mut control_rx, _data_rx) = make_active_session(16, 16, 64);

        {
            let fut = ns.call(NodeRpcOp::List, Duration::from_secs(30));
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("should not resolve"),
                () = tokio::task::yield_now() => {}
            }
        }
        assert!(lock_unpoison(&active.pending_rpcs).is_empty());
        let _ = control_rx.recv().await.unwrap();
        assert!(matches!(
            recv_msg(&mut control_rx).await,
            NodeMessage::RpcCancel { .. }
        ));

        {
            let fut = ns.open_stream(
                StreamTarget::Screenshot {
                    backend_ref: "vm-1".into(),
                },
                Duration::from_secs(30),
            );
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("should not resolve"),
                () = tokio::task::yield_now() => {}
            }
        }
        assert!(active.streams.is_empty());
        let _ = control_rx.recv().await.unwrap();
        assert!(matches!(
            recv_msg(&mut control_rx).await,
            NodeMessage::StreamClose { .. }
        ));
    }

    #[tokio::test]
    async fn evict_image_updates_cached_images_only_when_confirmed_absent() {
        let (ns, active, mut control_rx, _data_rx) = make_active_session(16, 16, 64);
        let (sha_keep, sha_evict) = ("a".repeat(64), "b".repeat(64));
        write_unpoison(&ns.state).capacity = Some(NodeCapacity {
            hostname: "node-1".into(),
            memory_total_mib: 16384,
            memory_available_mib: 8192,
            memory_reserved_mib: 2048,
            disk_total_gib: 500,
            disk_free_gib: 200,
            cpu_threads: 8,
            max_vms: 4,
            running_vms: 0,
            cached_images: vec![sha_keep.clone(), sha_evict.clone()],
            ..NodeCapacity::default()
        });

        let (res_skip, ()) =
            tokio::join!(ns.evict_image(&sha_evict, Duration::from_secs(5)), async {
                let (id, op) = recv_rpc_req(&mut control_rx).await;
                assert!(matches!(op, NodeRpcOp::EvictImage { ref sha256 } if sha256 == &sha_evict));
                reply_rpc(&active, id, NodeRpcResult::Bool(false));
            });
        assert!(!res_skip.unwrap());
        assert_eq!(
            ns.capacity().unwrap().cached_images,
            vec![sha_keep.clone(), sha_evict.clone()]
        );

        let sha_evict_upper = sha_evict.to_uppercase();
        let (res_evict, ()) = tokio::join!(
            ns.evict_image(&sha_evict_upper, Duration::from_secs(5)),
            async {
                let (id, _) = recv_rpc_req(&mut control_rx).await;
                reply_rpc(&active, id, NodeRpcResult::Bool(true));
            }
        );
        assert!(res_evict.unwrap());
        assert_eq!(ns.capacity().unwrap().cached_images, vec![sha_keep]);
    }

    #[tokio::test]
    async fn doctor_and_evict_cache_rpcs_roundtrip_and_update_cache_state() {
        let (ns, active, mut control_rx, _data_rx) = make_active_session(16, 16, 64);
        let (sha_keep, sha_evict) = ("a".repeat(64), "b".repeat(64));
        write_unpoison(&ns.state).capacity = Some(NodeCapacity {
            hostname: "node-1".into(),
            cached_images: vec![sha_keep.clone(), sha_evict.clone()],
            cache_used_bytes: Some(1_000),
            ..NodeCapacity::default()
        });

        let (doc_res, ()) = tokio::join!(ns.doctor(), async {
            let (id, op) = recv_rpc_req(&mut control_rx).await;
            assert!(matches!(op, NodeRpcOp::Doctor));
            reply_rpc(
                &active,
                id,
                NodeRpcResult::Doctor(NodeDoctorResponse {
                    node_id: String::new(),
                    checks: vec![],
                    summary: "All 0 checks passed.".into(),
                    exit_code: 0,
                    checked_at: OffsetDateTime::UNIX_EPOCH,
                }),
            );
        });
        let report = doc_res.unwrap();
        assert_eq!(report.node_id, "node-1");
        assert_eq!(report.exit_code, 0);

        let (evict_res, ()) = tokio::join!(ns.evict_cache(vec![sha_evict.clone()], false), async {
            let (id, op) = recv_rpc_req(&mut control_rx).await;
            assert!(matches!(
                op,
                NodeRpcOp::EvictCache {
                    ref sha256s,
                    all_unused: false
                } if sha256s == std::slice::from_ref(&sha_evict)
            ));
            reply_rpc(
                &active,
                id,
                NodeRpcResult::EvictCache(EvictCacheResponse {
                    evicted: vec![sha_evict.clone()],
                    skipped_in_use: vec![],
                    freed_bytes: 400,
                }),
            );
        });
        assert_eq!(evict_res.unwrap().freed_bytes, 400);
        let cap = ns.capacity().unwrap();
        assert_eq!(cap.cached_images, vec![sha_keep]);
        assert_eq!(cap.cache_used_bytes, Some(600));
    }

    #[tokio::test]
    async fn transport_stats_tracks_rtt_reconnects_streams_and_events() {
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = events.clone();

        let ns = Arc::new(NodeSession::new(
            NodeSessionConfig::new("node-obs", "Node Obs", "inst-1")
                .with_liveness_timeout(Duration::from_millis(180)),
        ));
        ns.set_event_listener(Arc::new(move |ev| {
            let tag = match ev {
                NodeSessionEvent::Connected { .. } => "connected",
                NodeSessionEvent::Heartbeat { .. } => "heartbeat",
                NodeSessionEvent::Disconnected { .. } => "disconnected",
            };
            lock_unpoison(&events_cb).push(tag.to_owned());
        }));

        let hello = sample_hello(
            "node-obs",
            "Node Obs",
            "0.1.0",
            "boot-obs-1",
            NodeCapabilities::default(),
            NodeCapacity {
                hostname: "obs.local".into(),
                memory_total_mib: 16384,
                memory_available_mib: 8192,
                cpu_threads: 8,
                ..NodeCapacity::default()
            },
            None,
        );

        let (srv_ws1, mut cli_ws1) = channel_ws_pair();
        let shut1 = CancellationToken::new();
        let t1 = tokio::spawn({
            let (ns, shut) = (ns.clone(), shut1.clone());
            async move { ns.accept_session(srv_ws1, shut).await }
        });
        send_ws_msg(&mut cli_ws1, &hello).await;
        let _welcome = cli_ws1.next().await.unwrap().unwrap();
        assert_eq!(ns.transport_stats().reconnect_count, 0);
        assert!(ns.transport_stats().connected_since.is_some());

        let ping_frame = tokio::time::timeout(Duration::from_secs(2), cli_ws1.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let WsFrame::Ping(payload) = ping_frame else {
            panic!("expected Ping, got {ping_frame:?}");
        };
        cli_ws1.send(WsFrame::Pong(payload)).await.unwrap();

        let hb = NodeMessage::Heartbeat {
            capacity: NodeCapacity {
                hostname: "obs.local".into(),
                memory_total_mib: 16384,
                memory_available_mib: 7000,
                cpu_threads: 8,
                cpu_usage_pct: Some(42.0),
                ..NodeCapacity::default()
            },
            capabilities: NodeCapabilities::default(),
        };
        send_ws_msg(&mut cli_ws1, &hb).await;
        cli_ws1.send(WsFrame::Close(None)).await.unwrap();
        t1.await.unwrap().unwrap();
        assert!(!ns.is_online());
        assert!(ns.transport_stats().connected_since.is_none());

        let (srv_ws2, mut cli_ws2) = channel_ws_pair();
        let shut2 = CancellationToken::new();
        let t2 = tokio::spawn({
            let (ns, shut) = (ns.clone(), shut2.clone());
            async move { ns.accept_session(srv_ws2, shut).await }
        });
        send_ws_msg(&mut cli_ws2, &hello).await;
        let _welcome2 = cli_ws2.next().await.unwrap().unwrap();
        assert_eq!(ns.transport_stats().reconnect_count, 1);
        assert!(ns.node_info().transport.is_some());
        shut2.cancel();
        t2.await.unwrap().unwrap();

        let recorded = lock_unpoison(&events).clone();
        for expected in ["connected", "heartbeat", "disconnected"] {
            assert!(recorded.iter().any(|e| e == expected), "{recorded:?}");
        }
    }

    #[tokio::test]
    async fn quiescing_gate_and_active_counts_behave_accurately() {
        let (ns, active, mut control_rx, _data_rx) = make_active_session(16, 16, 64);
        assert!(!ns.is_quiescing());
        assert_eq!((ns.active_rpc_count(), ns.active_stream_count()), (0, 0));

        let (reply_tx, _reply_rx) = oneshot::channel();
        lock_unpoison(&active.pending_rpcs).insert(
            101,
            PendingRpc {
                reply_tx,
                updates_tx: None,
                dropped_updates: Arc::new(AtomicU64::new(0)),
            },
        );
        let _reg = active.streams.register(202, 64, false);
        assert_eq!((ns.active_rpc_count(), ns.active_stream_count()), (1, 1));

        ns.set_quiescing(true);
        assert!(ns.is_quiescing());
        assert_eq!(
            ns.call(NodeRpcOp::List, Duration::from_secs(5))
                .await
                .unwrap_err()
                .code(),
            "conflict"
        );
        let stream_err = ns
            .open_stream(
                StreamTarget::Screenshot {
                    backend_ref: "vm-1".into(),
                },
                Duration::from_secs(5),
            )
            .await
            .err()
            .expect("expected conflict error while quiescing");
        assert_eq!(stream_err.code(), "conflict");

        let uid = Uuid::nil();
        let (apply_res, ()) = tokio::join!(
            ns.apply_update(uid, "0.4.0", "a".repeat(64), 250, Duration::from_secs(5)),
            async {
                let (id, op) = recv_rpc_req(&mut control_rx).await;
                assert!(matches!(
                    op,
                    NodeRpcOp::ApplyUpdate {
                        update_id,
                        restart_delay_ms: 250,
                        ..
                    } if update_id == uid
                ));
                reply_rpc(
                    &active,
                    id,
                    NodeRpcResult::UpdateApplying(ApplyUpdateAck { will_restart: true }),
                );
            }
        );
        assert_eq!(apply_res.unwrap(), ApplyUpdateAck { will_restart: true });

        ns.set_quiescing(false);
        assert!(!ns.is_quiescing());
        ns.disconnect("test done");
        assert_eq!((ns.active_rpc_count(), ns.active_stream_count()), (0, 0));
    }

    #[tokio::test]
    async fn update_only_handshake_enforces_rpc_and_stream_gating_and_tracks_boot_metadata() {
        #[derive(Debug, PartialEq, Eq)]
        struct ConnectedMeta {
            protocol_version: u32,
            boot_id: Option<String>,
            target_triple: Option<String>,
            update_only: bool,
        }
        let connected_meta: Arc<Mutex<Option<ConnectedMeta>>> = Arc::new(Mutex::new(None));
        let connected_meta_cb = connected_meta.clone();

        let cfg = NodeSessionConfig::new("node-skew", "Skew Node", "inst-skew")
            .with_controller_version(Some("0.5.0".into()))
            .with_handshake_policy(Arc::new(|ctx| {
                if ctx.node_version == "0.3.0" && ctx.capabilities.remote_update {
                    HandshakeDecision::UpdateOnly
                } else {
                    HandshakeDecision::Reject("incompatible worker".into())
                }
            }));
        let ns = Arc::new(NodeSession::new(cfg));
        ns.set_event_listener(Arc::new(move |ev| {
            if let NodeSessionEvent::Connected {
                protocol_version,
                boot_id,
                target_triple,
                update_only,
                ..
            } = ev
            {
                *lock_unpoison(&connected_meta_cb) = Some(ConnectedMeta {
                    protocol_version,
                    boot_id,
                    target_triple,
                    update_only,
                });
            }
        }));

        let (srv_ws, mut cli_ws) = channel_ws_pair();
        let shut = CancellationToken::new();
        let srv_task = tokio::spawn({
            let (ns, shut) = (ns.clone(), shut.clone());
            async move { ns.accept_session(srv_ws, shut).await }
        });

        let uid = Uuid::nil();
        let hello = sample_hello(
            "node-skew",
            "Skew Node",
            "0.3.0",
            "boot-skew-1",
            NodeCapabilities {
                remote_update: true,
                ..NodeCapabilities::default()
            },
            NodeCapacity::default(),
            Some(WorkerUpdateBootReport::PendingVerification {
                update_id: uid,
                previous_version: "0.2.9".into(),
            }),
        );
        send_ws_msg(&mut cli_ws, &hello).await;

        match recv_ws_msg(&mut cli_ws).await {
            NodeMessage::Welcome {
                protocol_version,
                controller_version,
                update_only,
                ..
            } => {
                assert_eq!(protocol_version, PROTOCOL_VERSION);
                assert_eq!(controller_version.as_deref(), Some("0.5.0"));
                assert!(update_only);
            }
            other => panic!("expected Welcome, got {other:?}"),
        }

        let snap = ns.snapshot();
        assert_eq!(snap.protocol_version, Some(PROTOCOL_VERSION));
        assert_eq!(snap.boot_id.as_deref(), Some("boot-skew-1"));
        assert_eq!(
            snap.target_triple.as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
        assert!(snap.update_only && ns.is_update_only());
        assert!(matches!(
            snap.update_report,
            Some(WorkerUpdateBootReport::PendingVerification { update_id, .. }) if update_id == uid
        ));
        assert_eq!(
            *lock_unpoison(&connected_meta),
            Some(ConnectedMeta {
                protocol_version: PROTOCOL_VERSION,
                boot_id: Some("boot-skew-1".into()),
                target_triple: Some("x86_64-unknown-linux-gnu".into()),
                update_only: true,
            })
        );

        assert_eq!(
            ns.call(NodeRpcOp::List, Duration::from_secs(5))
                .await
                .unwrap_err()
                .code(),
            "unsupported"
        );
        let stream_err = ns
            .open_stream(
                StreamTarget::Screenshot {
                    backend_ref: "vm-1".into(),
                },
                Duration::from_secs(5),
            )
            .await
            .err()
            .expect("expected unsupported error in update_only mode");
        assert_eq!(stream_err.code(), "unsupported");

        let staged = StagedUpdateInfo {
            target_version: "0.5.0".into(),
            target_triple: "x86_64-unknown-linux-gnu".into(),
            sha256: "c".repeat(64),
            already_installed: false,
        };
        let (stage_res, ()) = tokio::join!(
            ns.stage_update(
                uid,
                "0.5.0",
                true,
                Duration::from_secs(5),
                RpcOptions::default()
            ),
            respond_ws_rpc(
                &mut cli_ws,
                |op| assert!(matches!(
                    op,
                    NodeRpcOp::StageUpdate {
                        update_id,
                        target_version,
                        retry_failed: true
                    } if *update_id == uid && target_version == "0.5.0"
                )),
                NodeRpcResult::UpdateStaged(staged.clone()),
            ),
        );
        assert_eq!(stage_res.unwrap(), staged);

        let (confirm_res, ()) = tokio::join!(
            ns.confirm_update(uid, Duration::from_secs(5)),
            respond_ws_rpc(
                &mut cli_ws,
                |op| assert!(
                    matches!(op, NodeRpcOp::ConfirmUpdate { update_id } if *update_id == uid)
                ),
                NodeRpcResult::Unit,
            ),
        );
        confirm_res.unwrap();

        let (rb_res, ()) = tokio::join!(
            ns.rollback_update(uid, "health check failed", Duration::from_secs(5)),
            respond_ws_rpc(
                &mut cli_ws,
                |op| assert!(matches!(
                    op,
                    NodeRpcOp::RollbackUpdate { update_id, reason }
                        if *update_id == uid && reason == "health check failed"
                )),
                NodeRpcResult::Unit,
            ),
        );
        rb_res.unwrap();

        shut.cancel();
        srv_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn update_policy_overrides_live_capacity_and_subsequent_welcome() {
        let cfg = NodeSessionConfig::new("mac-1", "Mac", "inst-1")
            .with_max_vms(Some(1))
            .with_memory_reserve_mib(16_384);
        let ns = Arc::new(NodeSession::new(cfg));

        let (srv_ws1, mut cli_ws1) = channel_ws_pair();
        let shut1 = CancellationToken::new();
        let srv1 = tokio::spawn({
            let (ns, shut) = (Arc::clone(&ns), shut1.clone());
            async move { ns.accept_session(srv_ws1, shut).await }
        });

        let worker_cap = NodeCapacity {
            hostname: "mac-1".into(),
            memory_total_mib: 49_152,
            memory_available_mib: 32_768,
            memory_reserved_mib: 16_384,
            max_vms: 1,
            ..NodeCapacity::default()
        };
        let hello = sample_hello(
            "mac-1",
            "Mac",
            "0.1.4",
            "boot-1",
            NodeCapabilities::default(),
            worker_cap,
            None,
        );
        send_ws_msg(&mut cli_ws1, &hello).await;
        match recv_ws_msg(&mut cli_ws1).await {
            NodeMessage::Welcome {
                memory_reserve_mib,
                effective_max_vms,
                ..
            } => {
                assert_eq!(memory_reserve_mib, 16_384);
                assert_eq!(effective_max_vms, Some(1));
            }
            other => panic!("expected Welcome, got {other:?}"),
        }

        // Lower reserve below worker's local config and raise max_vms live.
        ns.update_policy(4_096, Some(2));
        let live_cap = ns.capacity().expect("capacity present");
        assert_eq!(live_cap.memory_reserved_mib, 4_096);
        assert_eq!(live_cap.max_vms, 2);
        let info = ns.node_info();
        assert_eq!(info.memory_reserve_mib, 4_096);
        assert_eq!(info.max_vms, Some(2));

        // Reconnect: Welcome must deliver the updated controller policy even though Hello still
        // advertises the worker's old 16_384 MiB / max_vms=1 local config.
        shut1.cancel();
        srv1.await.unwrap().unwrap();

        let (srv_ws2, mut cli_ws2) = channel_ws_pair();
        let shut2 = CancellationToken::new();
        let srv2 = tokio::spawn({
            let (ns, shut) = (Arc::clone(&ns), shut2.clone());
            async move { ns.accept_session(srv_ws2, shut).await }
        });
        send_ws_msg(&mut cli_ws2, &hello).await;
        match recv_ws_msg(&mut cli_ws2).await {
            NodeMessage::Welcome {
                memory_reserve_mib,
                effective_max_vms,
                ..
            } => {
                assert_eq!(memory_reserve_mib, 4_096);
                assert_eq!(effective_max_vms, Some(2));
            }
            other => panic!("expected Welcome, got {other:?}"),
        }

        shut2.cancel();
        srv2.await.unwrap().unwrap();
    }
}
