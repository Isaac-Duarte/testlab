//! Server-side WebSocket session manager (`NodeHub`) that tracks a remote Tart node's
//! liveness, capacity, RPC correlation table, and multiplexed binary streams.

mod session;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use lab_core::{LabError, LabResult, NodeCapacity, NodeInfo, NodeStatus, ProviderKind};
use time::OffsetDateTime;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::protocol::{
    LIVENESS_TIMEOUT, MAX_MACOS_CONCURRENT_VMS, MAX_STREAM_CHUNK_BYTES, NodeMessage, NodeRpcOp,
    NodeRpcResult, RpcError, StreamTarget, WsFrame, encode_stream_frame,
};

/// Bounded high-priority outbound control frame queue (`Ping`, `Pong`, `Heartbeat`, RPCs, stream control).
pub(super) const CONTROL_QUEUE_CAP: usize = 256;
/// Bounded outbound bulk data frame queue (binary stream chunks and in-band end-of-stream markers).
pub(super) const DATA_QUEUE_CAP: usize = 256;
/// Bounded per-stream inbound event queue for backpressure.
const STREAM_EVENT_CAP: usize = 128;

/// Static configuration of a remote Tart node managed by [`NodeHub`].
#[derive(Debug, Clone)]
pub struct NodeHubConfig {
    /// Expected node identifier (e.g. `"mac-node"`).
    pub node_id: String,
    /// Fallback display name shown before the node connects.
    pub node_name: String,
    /// Owning `labd` instance id sent in `Welcome` for multi-instance VM isolation.
    pub labd_instance_id: String,
    /// Server-side concurrent VM cap (clamped to `1..=2`).
    pub max_vms: u32,
    /// Maximum idle duration without inbound frames before tearing down a stalled session.
    pub liveness_timeout: Duration,
}

impl NodeHubConfig {
    /// Build a [`NodeHubConfig`] with sensible defaults (`liveness_timeout = 75s`, `max_vms` clamped `1..=2`).
    pub fn new(
        node_id: impl Into<String>,
        node_name: impl Into<String>,
        labd_instance_id: impl Into<String>,
        max_vms: u32,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            node_name: node_name.into(),
            labd_instance_id: labd_instance_id.into(),
            max_vms: max_vms.clamp(1, MAX_MACOS_CONCURRENT_VMS),
            liveness_timeout: LIVENESS_TIMEOUT,
        }
    }
}

/// Inbound event delivered to an [`OpenedStream`] consumer.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// Raw binary payload chunk belonging to this stream.
    Data(Vec<u8>),
    /// Peer signaled half-close (`StreamFin`).
    Fin,
    /// Stream reached terminal close (either cleanly or with an error).
    Close {
        bytes_transferred: Option<u64>,
        error: Option<RpcError>,
    },
}

pub(super) struct StreamSlot {
    pub(super) ready_tx: Option<oneshot::Sender<Result<(), RpcError>>>,
    pub(super) events_tx: mpsc::Sender<StreamEvent>,
}

pub(super) type RpcMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<NodeRpcResult, RpcError>>>>>;
pub(super) type StreamMap = Arc<Mutex<HashMap<u32, StreamSlot>>>;

#[derive(Clone)]
pub(super) struct ActiveSession {
    pub(super) session_id: u64,
    pub(super) control_tx: mpsc::Sender<WsFrame>,
    pub(super) data_tx: mpsc::Sender<WsFrame>,
    pub(super) pending_rpcs: RpcMap,
    pub(super) streams: StreamMap,
    pub(super) cancel: CancellationToken,
}

impl ActiveSession {
    pub(super) fn fail_all(&self, reason: &str) {
        self.cancel.cancel();
        let err = RpcError::backend(
            reason,
            Some("Wait for the Mac node to reconnect and retry."),
        );
        {
            let mut rpcs = lock_unpoison(&self.pending_rpcs);
            for (_, tx) in rpcs.drain() {
                let _ = tx.send(Err(err.clone()));
            }
        }
        {
            let mut streams = lock_unpoison(&self.streams);
            for (_, mut slot) in streams.drain() {
                if let Some(ready) = slot.ready_tx.take() {
                    let _ = ready.send(Err(err.clone()));
                }
                let _ = slot.events_tx.try_send(StreamEvent::Close {
                    bytes_transferred: None,
                    error: Some(err.clone()),
                });
            }
        }
    }
}

pub(super) struct HubState {
    pub(super) name: String,
    pub(super) status: NodeStatus,
    pub(super) version: Option<String>,
    pub(super) last_seen_at: Option<OffsetDateTime>,
    pub(super) capacity: Option<NodeCapacity>,
    pub(super) active: Option<ActiveSession>,
}

/// Coordinates the active outbound WebSocket session of a remote Tart Mac node.
///
/// Cheap to share behind `Arc<NodeHub>`. Safe to call concurrently from HTTP handlers,
/// `TartProvider` jobs, and VNC bridge tasks.
pub struct NodeHub {
    pub(super) config: NodeHubConfig,
    pub(super) state: RwLock<HubState>,
    pub(super) next_session_id: AtomicU64,
    next_rpc_id: AtomicU64,
    next_stream_id: AtomicU32,
}

impl NodeHub {
    /// Create a new [`NodeHub`] starting in [`NodeStatus::Offline`].
    pub fn new(mut config: NodeHubConfig) -> Self {
        config.max_vms = config.max_vms.clamp(1, MAX_MACOS_CONCURRENT_VMS);
        let initial_name = config.node_name.clone();
        Self {
            config,
            state: RwLock::new(HubState {
                name: initial_name,
                status: NodeStatus::Offline,
                version: None,
                last_seen_at: None,
                capacity: None,
                active: None,
            }),
            next_session_id: AtomicU64::new(1),
            next_rpc_id: AtomicU64::new(1),
            next_stream_id: AtomicU32::new(1),
        }
    }

    /// Configured node id.
    pub fn node_id(&self) -> &str {
        &self.config.node_id
    }

    /// Whether the remote node currently has a live WebSocket session.
    pub fn is_online(&self) -> bool {
        let s = read_unpoison(&self.state);
        s.status == NodeStatus::Online && s.active.is_some()
    }

    /// Latest capacity snapshot reported by the node, clamped to `labd`'s `max_vms` cap.
    pub fn capacity(&self) -> Option<NodeCapacity> {
        let s = read_unpoison(&self.state);
        s.capacity.clone().map(|mut c| {
            c.max_vms = c
                .max_vms
                .min(self.config.max_vms)
                .clamp(1, MAX_MACOS_CONCURRENT_VMS);
            c
        })
    }

    /// Effective maximum concurrent VMs allowed on this node (`min(labd, node, 2)`).
    pub fn effective_max_vms(&self) -> u32 {
        let s = read_unpoison(&self.state);
        let node_cap = s
            .capacity
            .as_ref()
            .map_or(self.config.max_vms, |c| c.max_vms);
        node_cap
            .min(self.config.max_vms)
            .clamp(1, MAX_MACOS_CONCURRENT_VMS)
    }

    /// Snapshot of [`NodeInfo`] for `GET /api/nodes` and `HostCapacity::nodes`.
    pub fn node_info(&self) -> NodeInfo {
        let s = read_unpoison(&self.state);
        let capacity = s.capacity.clone().map(|mut c| {
            c.max_vms = c
                .max_vms
                .min(self.config.max_vms)
                .clamp(1, MAX_MACOS_CONCURRENT_VMS);
            c
        });
        NodeInfo {
            id: self.config.node_id.clone(),
            name: s.name.clone(),
            provider: ProviderKind::Tart,
            status: s.status,
            version: s.version.clone(),
            last_seen_at: s.last_seen_at,
            capacity,
        }
    }

    /// Execute one RPC against the connected node, failing cleanly if offline or timed out.
    pub async fn call(&self, op: NodeRpcOp, timeout: Duration) -> LabResult<NodeRpcResult> {
        let session = self.active_session()?;
        let id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock_unpoison(&session.pending_rpcs).insert(id, tx);

        let req = NodeMessage::RpcRequest {
            id,
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            op,
        };
        let text = serde_json::to_string(&req)
            .map_err(|e| LabError::backend(format!("failed to encode node RPC: {e}"), None))?;

        if session.control_tx.send(WsFrame::Text(text)).await.is_err() {
            lock_unpoison(&session.pending_rpcs).remove(&id);
            return Err(offline_error());
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(rpc_err))) => Err(rpc_err.into_lab_error()),
            Ok(Err(_)) => Err(LabError::backend(
                "The Mac node disconnected while running the request",
                Some("Wait for the Mac node to reconnect and try again."),
            )),
            Err(_) => {
                lock_unpoison(&session.pending_rpcs).remove(&id);
                Err(LabError::backend(
                    format!(
                        "The Mac node did not answer within {}s",
                        timeout.as_secs().max(1)
                    ),
                    Some("Check that the Mac node is awake and Tart is responsive."),
                ))
            }
        }
    }

    /// Open a multiplexed binary stream (VNC TCP relay or file transfer) to the connected node.
    pub async fn open_stream(
        &self,
        target: StreamTarget,
        open_timeout: Duration,
    ) -> LabResult<OpenedStream> {
        let session = self.active_session()?;
        let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
        let (ready_tx, ready_rx) = oneshot::channel();
        let (events_tx, events_rx) = mpsc::channel(STREAM_EVENT_CAP);
        lock_unpoison(&session.streams).insert(
            stream_id,
            StreamSlot {
                ready_tx: Some(ready_tx),
                events_tx,
            },
        );

        let open_msg = NodeMessage::StreamOpen { stream_id, target };
        let text = serde_json::to_string(&open_msg).map_err(|e| {
            lock_unpoison(&session.streams).remove(&stream_id);
            LabError::backend(format!("failed to encode StreamOpen: {e}"), None)
        })?;

        if session.control_tx.send(WsFrame::Text(text)).await.is_err() {
            lock_unpoison(&session.streams).remove(&stream_id);
            return Err(offline_error());
        }

        match tokio::time::timeout(open_timeout, ready_rx).await {
            Ok(Ok(Ok(()))) => Ok(OpenedStream {
                stream_id,
                control_tx: session.control_tx,
                data_tx: session.data_tx,
                events_rx,
                streams: session.streams,
                closed: false,
            }),
            Ok(Ok(Err(rpc_err))) => {
                lock_unpoison(&session.streams).remove(&stream_id);
                Err(rpc_err.into_lab_error())
            }
            Ok(Err(_)) => {
                lock_unpoison(&session.streams).remove(&stream_id);
                Err(offline_error())
            }
            Err(_) => {
                lock_unpoison(&session.streams).remove(&stream_id);
                let _ = send_control(
                    &session.control_tx,
                    &NodeMessage::StreamClose {
                        stream_id,
                        bytes_transferred: None,
                        error: Some(RpcError::timeout("Stream open timed out", None)),
                    },
                )
                .await;
                Err(LabError::backend(
                    "Timed out opening stream to the Mac node",
                    Some("Check that the Mac node is online and retry."),
                ))
            }
        }
    }

    fn active_session(&self) -> LabResult<ActiveSession> {
        let s = read_unpoison(&self.state);
        s.active.clone().ok_or_else(offline_error)
    }
}

/// Handle to an open bidirectional binary stream between `labd` and the remote Mac node.
pub struct OpenedStream {
    stream_id: u32,
    control_tx: mpsc::Sender<WsFrame>,
    data_tx: mpsc::Sender<WsFrame>,
    events_rx: mpsc::Receiver<StreamEvent>,
    streams: StreamMap,
    closed: bool,
}

impl OpenedStream {
    /// Stream identifier carried in binary frames.
    pub const fn id(&self) -> u32 {
        self.stream_id
    }

    /// Send a raw binary chunk (automatically split if larger than [`MAX_STREAM_CHUNK_BYTES`]).
    pub async fn send_chunk(&self, data: &[u8]) -> LabResult<()> {
        for piece in data.chunks(MAX_STREAM_CHUNK_BYTES) {
            let frame = encode_stream_frame(self.stream_id, piece);
            self.data_tx
                .send(WsFrame::Binary(frame))
                .await
                .map_err(|_| offline_error())?;
        }
        Ok(())
    }

    /// Send a half-close (`StreamFin`) indicating `labd` has finished writing.
    ///
    /// Sent on the data lane so it cannot overtake preceding binary chunks for this stream.
    pub async fn send_fin(&self) -> LabResult<()> {
        send_control(
            &self.data_tx,
            &NodeMessage::StreamFin {
                stream_id: self.stream_id,
            },
        )
        .await
    }

    /// Receive the next [`StreamEvent`] from the remote node (`None` once closed).
    pub async fn recv(&mut self) -> Option<StreamEvent> {
        self.events_rx.recv().await
    }

    /// Explicitly close the stream and notify the remote node.
    ///
    /// Clean closes (`error.is_none()`) travel on the data lane to preserve ordering after any
    /// preceding binary chunks; error/abortive closes travel on the high-priority control lane.
    pub async fn close(mut self, error: Option<RpcError>) {
        self.closed = true;
        lock_unpoison(&self.streams).remove(&self.stream_id);
        let lane = if error.is_some() {
            &self.control_tx
        } else {
            &self.data_tx
        };
        let _ = send_control(
            lane,
            &NodeMessage::StreamClose {
                stream_id: self.stream_id,
                bytes_transferred: None,
                error,
            },
        )
        .await;
    }
}

impl Drop for OpenedStream {
    fn drop(&mut self) {
        if !self.closed {
            lock_unpoison(&self.streams).remove(&self.stream_id);
            if let Ok(text) = serde_json::to_string(&NodeMessage::StreamClose {
                stream_id: self.stream_id,
                bytes_transferred: None,
                error: None,
            }) {
                let _ = self.control_tx.try_send(WsFrame::Text(text));
            }
        }
    }
}

async fn send_control(tx: &mpsc::Sender<WsFrame>, msg: &NodeMessage) -> LabResult<()> {
    let text = serde_json::to_string(msg)
        .map_err(|e| LabError::backend(format!("failed to encode stream control: {e}"), None))?;
    tx.send(WsFrame::Text(text))
        .await
        .map_err(|_| offline_error())
}

pub(crate) fn offline_error() -> LabError {
    LabError::backend(
        "The Mac node is offline",
        Some("Start lab-tart-node on your Mac and wait a few seconds for it to reconnect."),
    )
}

pub(crate) fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn read_unpoison<T>(m: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn write_unpoison<T>(m: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}
