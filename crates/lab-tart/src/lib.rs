//! Remote Apple Silicon macOS Tart backend for Testlab.
//!
//! This crate has two halves that share one versioned WebSocket wire protocol ([`protocol`]):
//!
//! 1. **Server side (linked into `labd`):** [`NodeHub`] accepts outbound WebSocket sessions
//!    from remote Mac nodes, multiplexes JSON RPCs and binary streams, tracks liveness and
//!    [`lab_core::NodeCapacity`], and backs [`TartProvider`] (an implementation of
//!    [`lab_core::Provider`]) plus [`VncBridge`] (ephemeral loopback TCP relays for `guacd`).
//! 2. **Node side (`lab-tart-node` binary on macOS):** [`node`] connects outbound over `wss://`
//!    through Cloudflare Tunnel + Cloudflare Access, executes Tart CLI commands behind a
//!    testable [`node::TartRunner`] trait, samples macOS capacity via [`node::HostMetrics`],
//!    and relays local VNC TCP sockets and VirtioFS file transfers back to `labd`.
//!
//! Zero `libvirt`, `axum`, or `sqlx` dependencies are pulled in, so `lab-tart-node` builds
//! natively on Apple Silicon macOS and the full library + test suite compiles cleanly on Linux CI.

pub mod bridge;
pub mod hub;
pub mod local_provider;
pub mod node;
pub mod protocol;
pub mod provider;

pub use bridge::VncBridge;
pub use hub::{NodeHub, NodeHubConfig, OpenedStream, StreamEvent};
pub use local_provider::{
    LocalTartProvider, MacNodeMetricsProbe, TartConsoleDialer, TartWelcomeHooks,
};
pub use protocol::{
    ConsoleInfo, DEFAULT_MAX_PULL_FILE_BYTES, HEARTBEAT_INTERVAL, LIVENESS_TIMEOUT,
    MAX_MACOS_CONCURRENT_VMS, MAX_STREAM_CHUNK_BYTES, NodeMessage, NodeRpcOp, NodeRpcResult,
    PROTOCOL_VERSION, RpcError, RpcErrorCode, StreamTarget, VNC_BRIDGE_ACCEPT_TIMEOUT, WsFrame,
    decode_stream_frame, encode_stream_frame,
};
pub use provider::TartProvider;
