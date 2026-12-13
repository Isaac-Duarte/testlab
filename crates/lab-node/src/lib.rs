//! Controller-side Testlab Protocol v2 node transport, [`NodeSession`], [`RemoteProvider`], and
//! lazy zero-SSRF [`TcpBridge`].
//!
//! Linked by the central controller (`labd`) and by worker loopback integration tests, and
//! intentionally carries zero hypervisor (`lab-libvirt`/`virt`), database (`sqlx`), web server
//! (`axum`), HTTP client (`reqwest`), WebSocket client (`tokio-tungstenite`), or S3/R2
//! (`object_store`) dependencies:
//!
//! - [`session`]: Server-side [`NodeSession`] managing authentication-bound handshakes, atomic
//!   session replacement, priority control lane, non-blocking WS reader, per-stream credit flow
//!   control, and liveness supervision.
//! - [`bridge`]: Lazy single-use loopback [`TcpBridge`] for `guacd` console tunnels.
//! - [`provider`]: Generic [`RemoteProvider`] implementing [`lab_core::Provider`] over
//!   [`NodeSession`].
//! - [`protocol`]: Re-exported Protocol v2 wire contracts from [`lab_node_proto::protocol`].

pub mod bridge;
pub mod provider;
pub mod session;

pub use bridge::TcpBridge;
pub use lab_node_proto::protocol;
pub use lab_node_proto::protocol::{
    ApplyUpdateAck, ArtifactRef, DEFAULT_ARTIFACT_CHUNK_BYTES, DEFAULT_MAX_PULL_FILE_BYTES,
    DEFAULT_MAX_SCREENSHOT_BYTES, DEFAULT_STREAM_CREDIT_WINDOW, HANDSHAKE_TIMEOUT,
    HEARTBEAT_INTERVAL, ImageRef, LIVENESS_TIMEOUT, MAX_STREAM_CHUNK_BYTES,
    MIN_UPDATE_PROTOCOL_VERSION, NodeCapabilities, NodeMessage, NodeRpcOp, NodeRpcResult,
    PROTOCOL_VERSION, RemoteCreateSpec, RpcError, RpcErrorCode, SeedSpec, StagedUpdateInfo,
    StreamTarget, TCP_BRIDGE_ACCEPT_TIMEOUT, UploadGrant, UploadedArtifact, WorkerUpdateBootReport,
    WsFrame, decode_stream_frame, encode_stream_frame,
};
pub use provider::RemoteProvider;
pub use session::{
    HandshakeContext, HandshakeDecision, HandshakePolicy, NodeSession, NodeSessionConfig,
    NodeSessionEvent, NodeSessionEventListener, NodeSessionSnapshot, OpenedStream, RpcOptions,
    StreamEvent, StreamReader, StreamWriter,
};
