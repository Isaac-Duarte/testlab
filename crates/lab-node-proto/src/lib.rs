//! Lean Protocol v2 wire contracts, worker adapter traits, pure std-only IP/hash checks, and
//! host OS filesystem/subprocess utilities shared across controller, worker, and hypervisor
//! crates.
//!
//! Intentionally carries ZERO HTTP (`reqwest`), TLS (`rustls`), WebSocket (`tokio-tungstenite`),
//! archive (`tar`), retry (`backon`), or object-storage (`object_store`) dependencies so
//! hypervisor crates (`lab-libvirt`, `lab-tart`) stay lean and fast to compile.

pub mod fsutil;
pub mod hooks;
pub mod ip;
pub mod mux;
pub mod process;
pub mod protocol;
pub mod util;

pub use hooks::{
    ConsoleDialer, DefaultNodeHooks, DoctorHook, NodeHooks, NodeMetricsProbe,
    ProviderConsoleDialer, RpcContext, UpdateHook, WelcomeInfo,
};
pub use ip::{
    is_disallowed_guest_ip, is_forbidden_hostname, is_forbidden_ip, is_loopback_host,
    normalize_sha256,
};
pub use protocol::{
    ApplyUpdateAck, ArtifactRef, DEFAULT_ARTIFACT_CHUNK_BYTES, DEFAULT_MAX_PULL_FILE_BYTES,
    DEFAULT_MAX_SCREENSHOT_BYTES, DEFAULT_STREAM_CREDIT_WINDOW, HANDSHAKE_TIMEOUT,
    HEARTBEAT_INTERVAL, ImageRef, LIVENESS_TIMEOUT, MAX_STREAM_CHUNK_BYTES,
    MIN_UPDATE_PROTOCOL_VERSION, NodeCapabilities, NodeMessage, NodeRpcOp, NodeRpcResult,
    PROTOCOL_VERSION, RemoteCreateSpec, RpcError, RpcErrorCode, SeedSpec, StagedUpdateInfo,
    StreamTarget, TCP_BRIDGE_ACCEPT_TIMEOUT, UploadGrant, UploadedArtifact, WorkerUpdateBootReport,
    WsFrame, decode_stream_frame, encode_stream_frame,
};
pub use util::{
    SendJsonError, add_bounded_credits, lock_unpoison, read_unpoison, saturating_sub_atomic,
    send_json, try_send_json, write_unpoison,
};
