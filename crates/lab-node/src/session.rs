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

use lab_node_proto::protocol::{
    DEFAULT_ARTIFACT_CHUNK_BYTES, DEFAULT_STREAM_CREDIT_WINDOW, HANDSHAKE_TIMEOUT,
    LIVENESS_TIMEOUT, MAX_STREAM_CHUNK_BYTES, MIN_UPDATE_PROTOCOL_VERSION, NodeCapabilities,
    NodeMessage, NodeRpcOp, NodeRpcResult, PROTOCOL_VERSION, RpcError, StreamTarget, WsFrame,
    decode_stream_frame, encode_stream_frame,
};
use lab_node_proto::util::{
    add_bounded_credits, lock_unpoison, read_unpoison, saturating_sub_atomic, send_json,
    try_send_json, write_unpoison,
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
    /// Server-side minimum RAM reserve in MiB (`Welcome` advertises `max(server, node)`).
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

/// Inbound event delivered to an [`OpenedStream`] consumer.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// Zero-copy binary payload chunk belonging to this stream.
    Data(Bytes),
    /// Peer signaled half-close (`StreamFin`).
    Fin,
    /// Stream reached terminal close (either cleanly or with an error).
    Close {
        bytes_transferred: Option<u64>,
        error: Option<RpcError>,
    },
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

struct StreamSlot {
    ready_tx: Option<oneshot::Sender<Result<(), RpcError>>>,
    events_tx: mpsc::UnboundedSender<StreamEvent>,
    send_credits: Arc<Semaphore>,
    inbound_queued: Arc<AtomicU64>,
    fin_seen: bool,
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
    streams: StreamMap,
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
        if self.armed
            && let Some(slot) = lock_unpoison(&self.streams).remove(&self.stream_id)
        {
            slot.send_credits.close();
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
type StreamMap = Arc<Mutex<HashMap<u32, StreamSlot>>>;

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
    streams: StreamMap,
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
        {
            let mut streams = lock_unpoison(&self.streams);
            for (_, mut slot) in streams.drain() {
                slot.send_credits.close();
                if let Some(ready) = slot.ready_tx.take() {
                    let _ = ready.send(Err(err.clone()));
                }
                let _ = slot.events_tx.send(StreamEvent::Close {
                    bytes_transferred: None,
                    error: Some(err.clone()),
                });
            }
        }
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
    effective_max_vms: Option<u32>,
    ws_rtt_ms: Option<u64>,
    connected_since: Option<OffsetDateTime>,
    has_ever_connected: bool,
    reconnect_count: u64,
    active: Option<ActiveSession>,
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
        let active_streams = streams.map_or(0, |m| {
            u32::try_from(lock_unpoison(&m).len()).unwrap_or(u32::MAX)
        });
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
        let streams = read_unpoison(&self.state)
            .active
            .as_ref()
            .map(|a| a.streams.clone());
        streams.map_or(0, |m| lock_unpoison(&m).len())
    }

    /// Current effective VM concurrency cap (`None` = unlimited).
    pub fn effective_max_vms(&self) -> Option<u32> {
        read_unpoison(&self.state).effective_max_vms
    }

    /// Latest capacity snapshot reported by the node.
    pub fn capacity(&self) -> Option<NodeCapacity> {
        let s = read_unpoison(&self.state);
        s.capacity.clone().map(|mut c| {
            if let Some(cap) = s.effective_max_vms {
                c.max_vms = cap;
            }
            c
        })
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

    /// Best-effort targeted eviction of `sha256` from this worker's local artifact cache.
    ///
    /// Returns `Ok(true)` when the worker confirms no cache entry remains for `sha256`
    /// (evicted or already absent) and immediately removes `sha256` from this session's
    /// in-memory `capacity.cached_images`. Returns `Ok(false)` if the worker skipped eviction
    /// because the file is locked or still referenced by a VM backing chain.
    pub async fn evict_image(&self, sha256: &str, timeout: Duration) -> LabResult<bool> {
        match self
            .call(
                NodeRpcOp::EvictImage {
                    sha256: sha256.to_owned(),
                },
                timeout,
            )
            .await?
        {
            NodeRpcResult::Bool(absent) => {
                if absent {
                    self.remove_cached_image(sha256);
                }
                Ok(absent)
            }
            other => Err(LabError::backend(
                format!(
                    "Node '{}' returned an unexpected reply to evict_image: {:?}",
                    self.config.node_id, other
                ),
                None,
            )),
        }
    }

    /// Run host diagnostics (`NodeRpcOp::Doctor`) on the connected worker node.
    pub async fn doctor(&self) -> LabResult<NodeDoctorResponse> {
        self.doctor_with_timeout(DOCTOR_RPC_TIMEOUT).await
    }

    /// Run host diagnostics (`NodeRpcOp::Doctor`) on the connected worker node with an explicit timeout.
    pub async fn doctor_with_timeout(&self, timeout: Duration) -> LabResult<NodeDoctorResponse> {
        match self.call(NodeRpcOp::Doctor, timeout).await? {
            NodeRpcResult::Doctor(mut report) => {
                if report.node_id.is_empty() {
                    report.node_id.clone_from(&self.config.node_id);
                }
                Ok(report)
            }
            other => Err(LabError::backend(
                format!(
                    "Node '{}' returned an unexpected reply to doctor: {:?}",
                    self.config.node_id, other
                ),
                None,
            )),
        }
    }

    /// Evict specific SHA-256 digests and/or all unused cached artifacts (`NodeRpcOp::EvictCache`)
    /// from this worker's local artifact cache, immediately updating in-memory `cached_images`
    /// and `cache_used_bytes` on success.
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
        match self
            .call(
                NodeRpcOp::EvictCache {
                    sha256s,
                    all_unused,
                },
                timeout,
            )
            .await?
        {
            NodeRpcResult::EvictCache(resp) => {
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
            other => Err(LabError::backend(
                format!(
                    "Node '{}' returned an unexpected reply to evict_cache: {:?}",
                    self.config.node_id, other
                ),
                None,
            )),
        }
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
        match self
            .call_with_options(
                NodeRpcOp::StageUpdate {
                    update_id,
                    target_version: target_version.into(),
                    retry_failed,
                },
                timeout,
                opts,
            )
            .await?
        {
            NodeRpcResult::UpdateStaged(info) => Ok(info),
            other => Err(LabError::backend(
                format!(
                    "Node '{}' returned an unexpected reply to stage_update: {:?}",
                    self.config.node_id, other
                ),
                None,
            )),
        }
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
        match self
            .call(
                NodeRpcOp::ApplyUpdate {
                    update_id,
                    target_version: target_version.into(),
                    expected_sha256: expected_sha256.into(),
                    restart_delay_ms,
                },
                timeout,
            )
            .await?
        {
            NodeRpcResult::UpdateApplying(ack) => Ok(ack),
            other => Err(LabError::backend(
                format!(
                    "Node '{}' returned an unexpected reply to apply_update: {:?}",
                    self.config.node_id, other
                ),
                None,
            )),
        }
    }

    /// Confirm Level 2 controller health verification succeeded (`NodeRpcOp::ConfirmUpdate`).
    pub async fn confirm_update(&self, update_id: Uuid, timeout: Duration) -> LabResult<()> {
        match self
            .call(NodeRpcOp::ConfirmUpdate { update_id }, timeout)
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(LabError::backend(
                format!(
                    "Node '{}' returned an unexpected reply to confirm_update: {:?}",
                    self.config.node_id, other
                ),
                None,
            )),
        }
    }

    /// Request immediate local rollback to `.lab-node.prev` (`NodeRpcOp::RollbackUpdate`).
    pub async fn rollback_update(
        &self,
        update_id: Uuid,
        reason: impl Into<String>,
        timeout: Duration,
    ) -> LabResult<()> {
        match self
            .call(
                NodeRpcOp::RollbackUpdate {
                    update_id,
                    reason: reason.into(),
                },
                timeout,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(LabError::backend(
                format!(
                    "Node '{}' returned an unexpected reply to rollback_update: {:?}",
                    self.config.node_id, other
                ),
                None,
            )),
        }
    }

    /// Latest runtime capabilities reported by the node.
    pub fn capabilities(&self) -> NodeCapabilities {
        read_unpoison(&self.state).capabilities.clone()
    }

    /// Full live metadata snapshot for scheduler / `NodeRegistry` inspection.
    pub fn snapshot(&self) -> NodeSessionSnapshot {
        let (snap_base, streams) = {
            let s = read_unpoison(&self.state);
            let capacity = s.capacity.clone().map(|mut c| {
                if let Some(cap) = s.effective_max_vms {
                    c.max_vms = cap;
                }
                c
            });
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
        snap.transport.active_streams = streams.map_or(0, |m| {
            u32::try_from(lock_unpoison(&m).len()).unwrap_or(u32::MAX)
        });
        snap
    }

    /// Public [`NodeInfo`] projection for `GET /api/nodes`.
    pub fn node_info(&self) -> NodeInfo {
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
            memory_reserve_mib: self.config.memory_reserve_mib,
            max_vms: snap.effective_max_vms.or(self.config.max_vms),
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
        let (ready_tx, ready_rx) = oneshot::channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let send_credits = Arc::new(Semaphore::new(credit_window as usize));
        let inbound_queued = Arc::new(AtomicU64::new(0));

        lock_unpoison(&session.streams).insert(
            stream_id,
            StreamSlot {
                ready_tx: Some(ready_tx),
                events_tx,
                send_credits: send_credits.clone(),
                inbound_queued: inbound_queued.clone(),
                fin_seen: false,
            },
        );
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
                lock_unpoison(&session.streams).remove(&stream_id);
                return Err(LabError::backend(
                    format!("failed to encode StreamOpen: {e}"),
                    None,
                ));
            }
        };

        if session.control_tx.send(WsFrame::Text(text)).await.is_err() {
            guard.disarm();
            lock_unpoison(&session.streams).remove(&stream_id);
            return Err(self.offline_error());
        }

        match tokio::time::timeout(open_timeout, ready_rx).await {
            Ok(Ok(Ok(()))) => {
                guard.disarm();
                let closer = Arc::new(StreamCloseGuard {
                    stream_id,
                    control_tx: session.control_tx.clone(),
                    data_tx: session.data_tx.clone(),
                    send_credits: send_credits.clone(),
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
                lock_unpoison(&session.streams).remove(&stream_id);
                Err(rpc_err.into_lab_error())
            }
            Ok(Err(_)) => {
                guard.disarm();
                lock_unpoison(&session.streams).remove(&stream_id);
                Err(self.offline_error())
            }
            Err(_) => {
                guard.disarm();
                if let Some(slot) = lock_unpoison(&session.streams).remove(&stream_id) {
                    slot.send_credits.close();
                }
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
        let hello = match tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            while let Some(item) = ws_stream.next().await {
                match item {
                    Ok(WsFrame::Text(t)) => return Ok(t),
                    Ok(WsFrame::Ping(p)) => {
                        let _ = ws_sink.send(WsFrame::Pong(p)).await;
                    }
                    Ok(WsFrame::Pong(_)) => {}
                    Ok(WsFrame::Close(_)) => return Err("closed before Hello".to_owned()),
                    Ok(WsFrame::Binary(_)) => {
                        return Err("unexpected binary frame before Hello".to_owned());
                    }
                    Err(e) => return Err(format!("read error before Hello: {e}")),
                }
            }
            Err("stream ended before Hello".to_owned())
        })
        .await
        {
            Ok(Ok(text)) => serde_json::from_str::<NodeMessage>(&text)
                .map_err(|e| format!("invalid Hello JSON: {e}"))?,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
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

        let effective_max_vms = self.config.max_vms.map(|limit| {
            if capacity.max_vms > 0 {
                limit.min(capacity.max_vms)
            } else {
                limit
            }
        });
        let effective_reserve = self
            .config
            .memory_reserve_mib
            .max(capacity.memory_reserved_mib);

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
            streams: Arc::new(Mutex::new(HashMap::new())),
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
            let mut reported_cap = capacity;
            if let Some(cap) = effective_max_vms {
                reported_cap.max_vms = cap;
            }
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
            loop {
                let frame = tokio::select! {
                    biased;
                    ctrl = control_rx.recv() => match ctrl {
                        Some(f) => f,
                        None => return "outbound control channel closed".to_owned(),
                    },
                    data = data_rx.recv() => match data {
                        Some(f) => f,
                        None => return "outbound data channel closed".to_owned(),
                    },
                };
                if let Err(e) = ws_sink.send(frame).await {
                    return format!("outbound send error: {e}");
                }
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
                        let mut reported_cap = capacity;
                        if let Some(cap) = st.effective_max_vms {
                            reported_cap.max_vms = cap;
                        }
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
                        u32::try_from(lock_unpoison(&session.streams).len()).unwrap_or(u32::MAX);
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
            NodeMessage::StreamReady { stream_id } => {
                if let Some(slot) = lock_unpoison(&session.streams).get_mut(&stream_id)
                    && let Some(ready) = slot.ready_tx.take()
                {
                    let _ = ready.send(Ok(()));
                }
            }
            NodeMessage::StreamCredit { stream_id, bytes } => {
                let credits = lock_unpoison(&session.streams)
                    .get(&stream_id)
                    .map(|s| s.send_credits.clone());
                if let Some(credits) = credits {
                    add_bounded_credits(&credits, bytes, session.credit_window);
                }
            }
            NodeMessage::StreamFin { stream_id } => {
                let tx = {
                    let mut guard = lock_unpoison(&session.streams);
                    guard.get_mut(&stream_id).and_then(|s| {
                        if s.fin_seen {
                            None
                        } else {
                            s.fin_seen = true;
                            Some(s.events_tx.clone())
                        }
                    })
                };
                if let Some(tx) = tx
                    && tx.send(StreamEvent::Fin).is_err()
                {
                    lock_unpoison(&session.streams).remove(&stream_id);
                }
            }
            NodeMessage::StreamClose {
                stream_id,
                bytes_transferred,
                error,
            } => {
                if let Some(mut slot) = lock_unpoison(&session.streams).remove(&stream_id) {
                    slot.send_credits.close();
                    if let Some(ready) = slot.ready_tx.take() {
                        let err = error.clone().unwrap_or_else(|| {
                            RpcError::backend("Stream closed before ready", None)
                        });
                        let _ = ready.send(Err(err));
                    }
                    let _ = slot.events_tx.send(StreamEvent::Close {
                        bytes_transferred,
                        error,
                    });
                }
            }
            other => {
                tracing::debug!(node_id = %self.config.node_id, ?other, "ignoring unexpected message from node");
            }
        }
    }

    /// Synchronous, non-blocking zero-copy binary frame router enforcing per-stream credit bounds.
    fn handle_binary(&self, session: &ActiveSession, bytes: &Bytes) {
        let Some((stream_id, payload)) = decode_stream_frame(bytes) else {
            tracing::warn!(node_id = %self.config.node_id, len = bytes.len(), "ignoring short binary frame");
            return;
        };
        if payload.is_empty() {
            return;
        }
        let payload_len = payload.len() as u64;
        let max_buffered =
            u64::from(session.credit_window).saturating_add(MAX_STREAM_CHUNK_BYTES as u64);

        let target = lock_unpoison(&session.streams)
            .get(&stream_id)
            .map(|s| (s.events_tx.clone(), s.inbound_queued.clone()));
        let Some((tx, queued)) = target else {
            return;
        };

        let new_queued = queued.fetch_add(payload_len, Ordering::AcqRel) + payload_len;
        if new_queued > max_buffered {
            tracing::warn!(
                node_id = %self.config.node_id,
                stream_id,
                queued = new_queued,
                max_buffered,
                "closing stream that exceeded per-stream credit window"
            );
            if let Some(slot) = lock_unpoison(&session.streams).remove(&stream_id) {
                slot.send_credits.close();
                let _ = slot.events_tx.send(StreamEvent::Close {
                    bytes_transferred: None,
                    error: Some(RpcError::invalid(
                        "Peer exceeded per-stream credit window",
                        None,
                    )),
                });
            }
            try_send_json(
                &session.control_tx,
                &NodeMessage::StreamClose {
                    stream_id,
                    bytes_transferred: None,
                    error: Some(RpcError::invalid(
                        "Peer exceeded per-stream credit window",
                        None,
                    )),
                },
            );
            return;
        }

        if tx.send(StreamEvent::Data(payload)).is_err() {
            lock_unpoison(&session.streams).remove(&stream_id);
        }
    }
}

struct StreamCloseGuard {
    stream_id: u32,
    control_tx: mpsc::Sender<WsFrame>,
    data_tx: mpsc::Sender<WsFrame>,
    send_credits: Arc<Semaphore>,
    streams: StreamMap,
    closed: AtomicBool,
}

impl StreamCloseGuard {
    async fn close(&self, error: Option<RpcError>) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.send_credits.close();
        lock_unpoison(&self.streams).remove(&self.stream_id);
        let lane = if error.is_some() {
            &self.control_tx
        } else {
            &self.data_tx
        };
        let _ = tokio::time::timeout(
            STREAM_CLOSE_SEND_TIMEOUT,
            send_json(
                lane,
                &NodeMessage::StreamClose {
                    stream_id: self.stream_id,
                    bytes_transferred: None,
                    error,
                },
            ),
        )
        .await;
    }
}

impl Drop for StreamCloseGuard {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.send_credits.close();
            lock_unpoison(&self.streams).remove(&self.stream_id);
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
        let max_piece = MAX_STREAM_CHUNK_BYTES
            .min(self.credit_window as usize)
            .max(1);
        for piece in data.chunks(max_piece) {
            let need = u32::try_from(piece.len()).unwrap_or(u32::MAX);
            let credit_permit = self
                .send_credits
                .acquire_many(need)
                .await
                .map_err(|_| offline_error(&self.node_id))?;
            let tx_permit = self
                .data_tx
                .reserve()
                .await
                .map_err(|_| offline_error(&self.node_id))?;

            let frame = encode_stream_frame(self.stream_id, piece);
            credit_permit.forget();
            tx_permit.send(WsFrame::Binary(frame));
        }
        Ok(())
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
            self.flush_rx_credits().await;
        }
        let ev = self.events_rx.recv().await?;
        if let StreamEvent::Data(ref bytes) = ev {
            let n = bytes.len() as u64;
            saturating_sub_atomic(&self.inbound_queued, n);
            self.unacked_rx_bytes = self.unacked_rx_bytes.saturating_add(n);
            if self.unacked_rx_bytes >= threshold {
                self.try_flush_rx_credits();
            }
        }
        Some(ev)
    }

    fn try_flush_rx_credits(&mut self) {
        while self.unacked_rx_bytes > 0 {
            let Ok(permit) = self.control_tx.try_reserve() else {
                break;
            };
            let grant = u32::try_from(self.unacked_rx_bytes).unwrap_or(u32::MAX);
            let msg = NodeMessage::StreamCredit {
                stream_id: self.stream_id,
                bytes: grant,
            };
            let Ok(text) = serde_json::to_string(&msg) else {
                break;
            };
            self.unacked_rx_bytes -= u64::from(grant);
            permit.send(WsFrame::Text(text));
        }
    }

    async fn flush_rx_credits(&mut self) {
        while self.unacked_rx_bytes > 0 {
            let Ok(permit) = self.control_tx.reserve().await else {
                break;
            };
            let grant = u32::try_from(self.unacked_rx_bytes).unwrap_or(u32::MAX);
            let msg = NodeMessage::StreamCredit {
                stream_id: self.stream_id,
                bytes: grant,
            };
            let Ok(text) = serde_json::to_string(&msg) else {
                break;
            };
            self.unacked_rx_bytes -= u64::from(grant);
            permit.send(WsFrame::Text(text));
        }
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
            streams: Arc::new(Mutex::new(HashMap::new())),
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

    #[tokio::test]
    async fn opened_stream_recv_is_cancel_safe_when_control_tx_full() {
        let (ns, active, mut control_rx, _data_rx) = make_active_session(1, 4, 16);
        // Fill control_tx so credit flush cannot proceed immediately.
        active
            .control_tx
            .try_send(WsFrame::Text("filler".into()))
            .unwrap();

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let send_credits = Arc::new(Semaphore::new(16));
        let inbound_queued = Arc::new(AtomicU64::new(0));
        let closer = Arc::new(StreamCloseGuard {
            stream_id: 7,
            control_tx: active.control_tx.clone(),
            data_tx: active.data_tx.clone(),
            send_credits: send_credits.clone(),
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

        // Enqueue two 8-byte chunks (>= threshold=4).
        inbound_queued.fetch_add(16, Ordering::AcqRel);
        events_tx
            .send(StreamEvent::Data(Bytes::from_static(b"12345678")))
            .unwrap();
        events_tx
            .send(StreamEvent::Data(Bytes::from_static(b"abcdefgh")))
            .unwrap();

        // First recv succeeds immediately (try_reserve sees Full, leaves unacked_rx_bytes = 8).
        let first = reader.recv().await.unwrap();
        match first {
            StreamEvent::Data(b) => assert_eq!(&b[..], b"12345678"),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(reader.unacked_rx_bytes, 8);

        // Second recv must await control_tx capacity BEFORE popping the second event;
        // cancelling it inside select! must NOT lose the second chunk or the 8 unacked bytes.
        tokio::select! {
            biased;
            _ = reader.recv() => panic!("recv should have blocked on full control_tx"),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(reader.unacked_rx_bytes, 8);

        // Drain the filler so credit flush can proceed; second chunk must arrive intact!
        let _ = control_rx.recv().await.unwrap();
        let second = reader.recv().await.unwrap();
        match second {
            StreamEvent::Data(b) => assert_eq!(&b[..], b"abcdefgh"),
            other => panic!("unexpected {other:?}"),
        }
        // Credit frame for the first 8 bytes was sent before popping the second chunk.
        let WsFrame::Text(credit_txt) = control_rx.recv().await.unwrap() else {
            panic!("expected StreamCredit");
        };
        let msg: NodeMessage = serde_json::from_str(&credit_txt).unwrap();
        assert!(matches!(
            msg,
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
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        lock_unpoison(&active.streams).insert(
            9,
            StreamSlot {
                ready_tx: None,
                events_tx,
                send_credits: Arc::new(Semaphore::new(64)),
                inbound_queued: Arc::new(AtomicU64::new(0)),
                fin_seen: false,
            },
        );

        // Flood 10_000 zero-byte binary frames -> all dropped.
        let zero_frame = encode_stream_frame(9, &[]);
        for _ in 0..10_000 {
            ns.handle_binary(&active, &zero_frame);
        }
        assert!(events_rx.try_recv().is_err());

        // Flood 1_000 duplicate StreamFin messages -> only 1 delivered.
        let fin_json = serde_json::to_string(&NodeMessage::StreamFin { stream_id: 9 }).unwrap();
        for _ in 0..1_000 {
            ns.handle_text(&active, 1, &fin_json);
        }
        assert!(matches!(events_rx.try_recv(), Ok(StreamEvent::Fin)));
        assert!(events_rx.try_recv().is_err());

        // Flood 2_000 RpcLog messages without draining -> bounded at RPC_UPDATES_QUEUE_CAP with drops counted.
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
        let mut drained = 0usize;
        while updates_rx.try_recv().is_ok() {
            drained += 1;
        }
        assert_eq!(drained, RPC_UPDATES_QUEUE_CAP);
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            (2_000 - RPC_UPDATES_QUEUE_CAP) as u64
        );
        assert_eq!(
            ns.dropped_rpc_updates(),
            (2_000 - RPC_UPDATES_QUEUE_CAP) as u64
        );
    }

    #[tokio::test]
    async fn dropped_rpc_and_open_stream_futures_clean_maps_and_notify_worker() {
        let (ns, active, mut control_rx, _data_rx) = make_active_session(16, 16, 64);

        // Start call_with_options and drop it before any reply arrives.
        {
            let fut = ns.call(NodeRpcOp::List, Duration::from_secs(30));
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("should not resolve"),
                () = tokio::task::yield_now() => {}
            }
            // `fut` drops here -> PendingRpcGuard must remove entry and send RpcCancel.
        }
        assert!(lock_unpoison(&active.pending_rpcs).is_empty());
        let _req = control_rx.recv().await.unwrap();
        let WsFrame::Text(cancel_txt) = control_rx.recv().await.unwrap() else {
            panic!("expected RpcCancel");
        };
        let cancel_msg: NodeMessage = serde_json::from_str(&cancel_txt).unwrap();
        assert!(matches!(cancel_msg, NodeMessage::RpcCancel { .. }));

        // Start open_stream and drop it before StreamReady arrives.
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
        assert!(lock_unpoison(&active.streams).is_empty());
        let _open = control_rx.recv().await.unwrap();
        let WsFrame::Text(close_txt) = control_rx.recv().await.unwrap() else {
            panic!("expected StreamClose");
        };
        let close_msg: NodeMessage = serde_json::from_str(&close_txt).unwrap();
        assert!(matches!(close_msg, NodeMessage::StreamClose { .. }));
    }

    #[tokio::test]
    async fn evict_image_updates_cached_images_only_when_confirmed_absent() {
        let (ns, active, mut control_rx, _data_rx) = make_active_session(16, 16, 64);
        let sha_keep = "a".repeat(64);
        let sha_evict = "b".repeat(64);
        {
            let mut st = write_unpoison(&ns.state);
            st.capacity = Some(NodeCapacity {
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
        }

        // Case 1: worker skips eviction (`Bool(false)`) -> cached_images stays intact.
        let ns_ref = &ns;
        let active_ref = &active;
        let (res_skip, ()) = tokio::join!(
            ns_ref.evict_image(&sha_evict, Duration::from_secs(5)),
            async {
                let WsFrame::Text(txt) = control_rx.recv().await.unwrap() else {
                    panic!("expected RpcRequest");
                };
                let NodeMessage::RpcRequest { id, op, .. } = serde_json::from_str(&txt).unwrap()
                else {
                    panic!("expected RpcRequest");
                };
                assert!(matches!(op, NodeRpcOp::EvictImage { ref sha256 } if sha256 == &sha_evict));
                let slot = lock_unpoison(&active_ref.pending_rpcs).remove(&id).unwrap();
                let _ = slot.reply_tx.send(Ok(NodeRpcResult::Bool(false)));
            }
        );
        assert!(!res_skip.unwrap());
        assert_eq!(
            ns.capacity().unwrap().cached_images,
            vec![sha_keep.clone(), sha_evict.clone()]
        );

        // Case 2: worker confirms eviction (`Bool(true)`) -> sha_evict immediately removed.
        let sha_evict_upper = sha_evict.to_uppercase();
        let (res_evict, ()) = tokio::join!(
            ns_ref.evict_image(&sha_evict_upper, Duration::from_secs(5)),
            async {
                let WsFrame::Text(txt) = control_rx.recv().await.unwrap() else {
                    panic!("expected RpcRequest");
                };
                let NodeMessage::RpcRequest { id, .. } = serde_json::from_str(&txt).unwrap() else {
                    panic!("expected RpcRequest");
                };
                let slot = lock_unpoison(&active_ref.pending_rpcs).remove(&id).unwrap();
                let _ = slot.reply_tx.send(Ok(NodeRpcResult::Bool(true)));
            }
        );
        assert!(res_evict.unwrap());
        assert_eq!(ns.capacity().unwrap().cached_images, vec![sha_keep]);
    }

    #[tokio::test]
    async fn doctor_and_evict_cache_rpcs_roundtrip_and_update_cache_state() {
        let (ns, active, mut control_rx, _data_rx) = make_active_session(16, 16, 64);
        let sha_keep = "a".repeat(64);
        let sha_evict = "b".repeat(64);
        {
            let mut st = write_unpoison(&ns.state);
            st.capacity = Some(NodeCapacity {
                hostname: "node-1".into(),
                cached_images: vec![sha_keep.clone(), sha_evict.clone()],
                cache_used_bytes: Some(1_000),
                ..NodeCapacity::default()
            });
        }

        let ns_ref = &ns;
        let active_ref = &active;
        let (doc_res, ()) = tokio::join!(ns_ref.doctor(), async {
            let WsFrame::Text(txt) = control_rx.recv().await.unwrap() else {
                panic!("expected RpcRequest");
            };
            let NodeMessage::RpcRequest { id, op, .. } = serde_json::from_str(&txt).unwrap() else {
                panic!("expected RpcRequest");
            };
            assert!(matches!(op, NodeRpcOp::Doctor));
            let slot = lock_unpoison(&active_ref.pending_rpcs).remove(&id).unwrap();
            let _ = slot
                .reply_tx
                .send(Ok(NodeRpcResult::Doctor(NodeDoctorResponse {
                    node_id: String::new(),
                    checks: vec![],
                    summary: "All 0 checks passed.".into(),
                    exit_code: 0,
                    checked_at: OffsetDateTime::UNIX_EPOCH,
                })));
        });
        let report = doc_res.unwrap();
        assert_eq!(report.node_id, "node-1");
        assert_eq!(report.exit_code, 0);

        let (evict_res, ()) =
            tokio::join!(ns_ref.evict_cache(vec![sha_evict.clone()], false), async {
                let WsFrame::Text(txt) = control_rx.recv().await.unwrap() else {
                    panic!("expected RpcRequest");
                };
                let NodeMessage::RpcRequest { id, op, .. } = serde_json::from_str(&txt).unwrap()
                else {
                    panic!("expected RpcRequest");
                };
                assert!(matches!(
                    op,
                    NodeRpcOp::EvictCache {
                        ref sha256s,
                        all_unused: false
                    } if sha256s == std::slice::from_ref(&sha_evict)
                ));
                let slot = lock_unpoison(&active_ref.pending_rpcs).remove(&id).unwrap();
                let _ = slot
                    .reply_tx
                    .send(Ok(NodeRpcResult::EvictCache(EvictCacheResponse {
                        evicted: vec![sha_evict.clone()],
                        skipped_in_use: vec![],
                        freed_bytes: 400,
                    })));
            });
        let evicted = evict_res.unwrap();
        assert_eq!(evicted.freed_bytes, 400);
        let cap = ns.capacity().unwrap();
        assert_eq!(cap.cached_images, vec![sha_keep]);
        assert_eq!(cap.cache_used_bytes, Some(600));
    }

    #[tokio::test]
    async fn transport_stats_tracks_rtt_reconnects_streams_and_events() {
        // In-memory duplex WsFrame pair.
        struct ChannelWs {
            tx: mpsc::UnboundedSender<WsFrame>,
            rx: mpsc::UnboundedReceiver<WsFrame>,
        }
        impl Stream for ChannelWs {
            type Item = Result<WsFrame, &'static str>;
            fn poll_next(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Self::Item>> {
                self.rx.poll_recv(cx).map(|opt| opt.map(Ok))
            }
        }
        impl Sink<WsFrame> for ChannelWs {
            type Error = &'static str;
            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn start_send(
                self: std::pin::Pin<&mut Self>,
                item: WsFrame,
            ) -> Result<(), Self::Error> {
                self.tx.send(item).map_err(|_| "closed")
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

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
        let make_pair = || {
            let (tx1, rx1) = mpsc::unbounded_channel();
            let (tx2, rx2) = mpsc::unbounded_channel();
            (
                ChannelWs { tx: tx1, rx: rx2 },
                ChannelWs { tx: tx2, rx: rx1 },
            )
        };

        let hello = NodeMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            node_id: "node-obs".into(),
            node_name: "Node Obs".into(),
            node_version: "0.1.0".into(),
            provider: ProviderKind::Libvirt,
            arch: "x86_64".into(),
            supported_os: vec![OsFamily::Linux],
            capabilities: NodeCapabilities::default(),
            capacity: NodeCapacity {
                hostname: "obs.local".into(),
                memory_total_mib: 16384,
                memory_available_mib: 8192,
                cpu_threads: 8,
                ..NodeCapacity::default()
            },
            target_triple: Some("x86_64-unknown-linux-gnu".into()),
            boot_id: Some("boot-obs-1".into()),
            min_protocol_version: Some(MIN_UPDATE_PROTOCOL_VERSION),
            max_protocol_version: Some(PROTOCOL_VERSION),
            update_report: None,
        };

        // First connection: reconnect_count == 0, RTT measured on Ping/Pong, Heartbeat emitted.
        let (srv_ws1, mut cli_ws1) = make_pair();
        let ns1 = ns.clone();
        let shut1 = CancellationToken::new();
        let shut1_c = shut1.clone();
        let t1 = tokio::spawn(async move { ns1.accept_session(srv_ws1, shut1_c).await });
        cli_ws1
            .send(WsFrame::Text(serde_json::to_string(&hello).unwrap()))
            .await
            .unwrap();
        let _welcome = cli_ws1.next().await.unwrap().unwrap();
        assert_eq!(ns.transport_stats().reconnect_count, 0);
        assert!(ns.transport_stats().connected_since.is_some());

        // Wait for server-initiated Ping and echo Pong back.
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
        cli_ws1
            .send(WsFrame::Text(serde_json::to_string(&hb).unwrap()))
            .await
            .unwrap();
        // Close cleanly so reader_fut processes Pong + Heartbeat before exiting.
        cli_ws1.send(WsFrame::Close(None)).await.unwrap();
        t1.await.unwrap().unwrap();
        assert!(!ns.is_online());
        assert!(ns.transport_stats().connected_since.is_none());

        // Second connection: reconnect_count increments to 1.
        let (srv_ws2, mut cli_ws2) = make_pair();
        let ns2 = ns.clone();
        let shut2 = CancellationToken::new();
        let shut2_c = shut2.clone();
        let t2 = tokio::spawn(async move { ns2.accept_session(srv_ws2, shut2_c).await });
        cli_ws2
            .send(WsFrame::Text(serde_json::to_string(&hello).unwrap()))
            .await
            .unwrap();
        let _welcome2 = cli_ws2.next().await.unwrap().unwrap();
        assert_eq!(ns.transport_stats().reconnect_count, 1);
        assert!(ns.node_info().transport.is_some());
        shut2.cancel();
        t2.await.unwrap().unwrap();

        let recorded = lock_unpoison(&events).clone();
        assert!(recorded.contains(&"connected".to_owned()), "{recorded:?}");
        assert!(recorded.contains(&"heartbeat".to_owned()), "{recorded:?}");
        assert!(
            recorded.contains(&"disconnected".to_owned()),
            "{recorded:?}"
        );
    }

    #[tokio::test]
    async fn quiescing_gate_and_active_counts_behave_accurately() {
        let (ns, active, mut control_rx, _data_rx) = make_active_session(16, 16, 64);
        assert!(!ns.is_quiescing());
        assert_eq!(ns.active_rpc_count(), 0);
        assert_eq!(ns.active_stream_count(), 0);

        // Start one in-flight RPC and one open stream to verify active counts.
        let (reply_tx, _reply_rx) = oneshot::channel();
        lock_unpoison(&active.pending_rpcs).insert(
            101,
            PendingRpc {
                reply_tx,
                updates_tx: None,
                dropped_updates: Arc::new(AtomicU64::new(0)),
            },
        );
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        lock_unpoison(&active.streams).insert(
            202,
            StreamSlot {
                ready_tx: None,
                events_tx,
                send_credits: Arc::new(Semaphore::new(64)),
                inbound_queued: Arc::new(AtomicU64::new(0)),
                fin_seen: false,
            },
        );
        assert_eq!(ns.active_rpc_count(), 1);
        assert_eq!(ns.active_stream_count(), 1);

        // Enable quiescing gate: hypervisor RPCs and streams fail with Conflict, while update RPCs succeed.
        ns.set_quiescing(true);
        assert!(ns.is_quiescing());
        let list_err = ns
            .call(NodeRpcOp::List, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(list_err.code(), "conflict");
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
        let ns_ref = &ns;
        let active_ref = &active;
        let (apply_res, ()) = tokio::join!(
            ns_ref.apply_update(uid, "0.4.0", "a".repeat(64), 250, Duration::from_secs(5)),
            async {
                let WsFrame::Text(txt) = control_rx.recv().await.unwrap() else {
                    panic!("expected RpcRequest");
                };
                let NodeMessage::RpcRequest { id, op, .. } = serde_json::from_str(&txt).unwrap()
                else {
                    panic!("expected RpcRequest");
                };
                assert!(matches!(
                    op,
                    NodeRpcOp::ApplyUpdate {
                        update_id,
                        restart_delay_ms: 250,
                        ..
                    } if update_id == uid
                ));
                let slot = lock_unpoison(&active_ref.pending_rpcs).remove(&id).unwrap();
                let _ = slot
                    .reply_tx
                    .send(Ok(NodeRpcResult::UpdateApplying(ApplyUpdateAck {
                        will_restart: true,
                    })));
            }
        );
        assert_eq!(apply_res.unwrap(), ApplyUpdateAck { will_restart: true });

        ns.set_quiescing(false);
        assert!(!ns.is_quiescing());
        ns.disconnect("test done");
        assert_eq!(ns.active_rpc_count(), 0);
        assert_eq!(ns.active_stream_count(), 0);
    }

    #[tokio::test]
    async fn update_only_handshake_enforces_rpc_and_stream_gating_and_tracks_boot_metadata() {
        struct ChannelWs {
            tx: mpsc::UnboundedSender<WsFrame>,
            rx: mpsc::UnboundedReceiver<WsFrame>,
        }
        impl Stream for ChannelWs {
            type Item = Result<WsFrame, &'static str>;
            fn poll_next(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Self::Item>> {
                self.rx.poll_recv(cx).map(|opt| opt.map(Ok))
            }
        }
        impl Sink<WsFrame> for ChannelWs {
            type Error = &'static str;
            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn start_send(
                self: std::pin::Pin<&mut Self>,
                item: WsFrame,
            ) -> Result<(), Self::Error> {
                self.tx.send(item).map_err(|_| "closed")
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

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

        let (tx1, rx1) = mpsc::unbounded_channel();
        let (tx2, rx2) = mpsc::unbounded_channel();
        let srv_ws = ChannelWs { tx: tx1, rx: rx2 };
        let mut cli_ws = ChannelWs { tx: tx2, rx: rx1 };

        let shut = CancellationToken::new();
        let shut_c = shut.clone();
        let ns_srv = ns.clone();
        let srv_task = tokio::spawn(async move { ns_srv.accept_session(srv_ws, shut_c).await });

        let uid = Uuid::nil();
        let hello = NodeMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            node_id: "node-skew".into(),
            node_name: "Skew Node".into(),
            node_version: "0.3.0".into(),
            provider: ProviderKind::Libvirt,
            arch: "x86_64".into(),
            supported_os: vec![OsFamily::Linux],
            capabilities: NodeCapabilities {
                remote_update: true,
                ..NodeCapabilities::default()
            },
            capacity: NodeCapacity::default(),
            target_triple: Some("x86_64-unknown-linux-gnu".into()),
            boot_id: Some("boot-skew-1".into()),
            min_protocol_version: Some(MIN_UPDATE_PROTOCOL_VERSION),
            max_protocol_version: Some(PROTOCOL_VERSION),
            update_report: Some(WorkerUpdateBootReport::PendingVerification {
                update_id: uid,
                previous_version: "0.2.9".into(),
            }),
        };
        cli_ws
            .send(WsFrame::Text(serde_json::to_string(&hello).unwrap()))
            .await
            .unwrap();

        let WsFrame::Text(wtxt) = cli_ws.next().await.unwrap().unwrap() else {
            panic!("expected Welcome text frame");
        };
        match serde_json::from_str::<NodeMessage>(&wtxt).unwrap() {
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

        // Snapshot and Connected event carry all new fields.
        let snap = ns.snapshot();
        assert_eq!(snap.protocol_version, Some(PROTOCOL_VERSION));
        assert_eq!(snap.boot_id.as_deref(), Some("boot-skew-1"));
        assert_eq!(
            snap.target_triple.as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );
        assert!(snap.update_only);
        assert!(ns.is_update_only());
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

        // Hypervisor RPCs and streams are rejected with Unsupported.
        let list_err = ns
            .call(NodeRpcOp::List, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(list_err.code(), "unsupported");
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

        // Update RPCs (StageUpdate, ConfirmUpdate, RollbackUpdate) are permitted.
        let ns_call = ns.clone();
        let stage_task = tokio::spawn(async move {
            ns_call
                .stage_update(
                    uid,
                    "0.5.0",
                    true,
                    Duration::from_secs(5),
                    RpcOptions::default(),
                )
                .await
        });
        let WsFrame::Text(req_txt) = cli_ws.next().await.unwrap().unwrap() else {
            panic!("expected RpcRequest");
        };
        let NodeMessage::RpcRequest { id, op, .. } = serde_json::from_str(&req_txt).unwrap() else {
            panic!("expected RpcRequest");
        };
        assert!(matches!(
            op,
            NodeRpcOp::StageUpdate {
                update_id,
                ref target_version,
                retry_failed: true
            } if update_id == uid && target_version == "0.5.0"
        ));
        let staged = StagedUpdateInfo {
            target_version: "0.5.0".into(),
            target_triple: "x86_64-unknown-linux-gnu".into(),
            sha256: "c".repeat(64),
            already_installed: false,
        };
        cli_ws
            .send(WsFrame::Text(
                serde_json::to_string(&NodeMessage::RpcResponse {
                    id,
                    result: Ok(NodeRpcResult::UpdateStaged(staged.clone())),
                })
                .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(stage_task.await.unwrap().unwrap(), staged);

        // ConfirmUpdate & RollbackUpdate helpers also round-trip.
        let ns_confirm = ns.clone();
        let confirm_task =
            tokio::spawn(
                async move { ns_confirm.confirm_update(uid, Duration::from_secs(5)).await },
            );
        let WsFrame::Text(ct) = cli_ws.next().await.unwrap().unwrap() else {
            panic!("expected ConfirmUpdate RpcRequest");
        };
        let NodeMessage::RpcRequest {
            id: cid, op: cop, ..
        } = serde_json::from_str(&ct).unwrap()
        else {
            panic!("expected ConfirmUpdate");
        };
        assert!(matches!(cop, NodeRpcOp::ConfirmUpdate { update_id } if update_id == uid));
        cli_ws
            .send(WsFrame::Text(
                serde_json::to_string(&NodeMessage::RpcResponse {
                    id: cid,
                    result: Ok(NodeRpcResult::Unit),
                })
                .unwrap(),
            ))
            .await
            .unwrap();
        confirm_task.await.unwrap().unwrap();

        let ns_rb = ns.clone();
        let rb_task = tokio::spawn(async move {
            ns_rb
                .rollback_update(uid, "health check failed", Duration::from_secs(5))
                .await
        });
        let WsFrame::Text(rt) = cli_ws.next().await.unwrap().unwrap() else {
            panic!("expected RollbackUpdate RpcRequest");
        };
        let NodeMessage::RpcRequest {
            id: rid, op: rop, ..
        } = serde_json::from_str(&rt).unwrap()
        else {
            panic!("expected RollbackUpdate");
        };
        assert!(matches!(
            rop,
            NodeRpcOp::RollbackUpdate { update_id, ref reason }
                if update_id == uid && reason == "health check failed"
        ));
        cli_ws
            .send(WsFrame::Text(
                serde_json::to_string(&NodeMessage::RpcResponse {
                    id: rid,
                    result: Ok(NodeRpcResult::Unit),
                })
                .unwrap(),
            ))
            .await
            .unwrap();
        rb_task.await.unwrap().unwrap();

        shut.cancel();
        srv_task.await.unwrap().unwrap();
    }
}
