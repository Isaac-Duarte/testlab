//! Shared Testlab distributed worker node transport and Protocol v2 contracts.
//!
//! This library crate is linked by both the central controller (`labd`) and platform worker
//! binaries (`lab-node-bin`), and intentionally carries zero hypervisor (`lab-libvirt`/`virt`),
//! database (`sqlx`), web server (`axum`), or S3/R2 (`object_store`) dependencies:
//!
//! - [`protocol`]: Protocol v2 wire messages (`Hello`/`Welcome`, `Heartbeat`, `RpcRequest`,
//!   `RpcProgress`/`RpcLog`/`RpcCancel`/`RpcResponse`, `StreamOpen`/`StreamReady`/`StreamCredit`/
//!   `StreamFin`/`StreamClose`), zero-copy [`bytes::Bytes`] stream framing, and SSRF-safe
//!   [`StreamTarget`].
//! - [`session`]: Server-side [`NodeSession`] managing authentication-bound handshakes, atomic
//!   session replacement, priority control lane, non-blocking WS reader, per-stream credit flow
//!   control, and liveness supervision.
//! - [`bridge`]: Lazy single-use loopback [`TcpBridge`] for `guacd` console tunnels.
//! - [`provider`]: Generic [`RemoteProvider`] implementing [`lab_core::Provider`] over
//!   [`NodeSession`].
//! - [`client`]: Generic worker [`NodeClient`] wrapping any `Arc<dyn lab_core::Provider>` +
//!   [`NodeMetricsProbe`] + [`ConsoleDialer`], with `backon` reconnect backoff, `--ca-cert`
//!   loading via `rustls-pki-types`, decoupled capacity probing, 75s liveness watchdog, and
//!   cooperative RPC cancellation/progress/log streaming.
//! - [`ssrf`]: Shared [`SafeDnsResolver`] and URL/IP safety validators used by both `labd` and
//!   `lab-node` object downloads.

pub mod bridge;
pub mod client;
pub mod protocol;
pub mod provider;
pub mod session;
pub mod ssrf;

pub use bridge::TcpBridge;
pub use client::{
    ConsoleDialer, DefaultNodeHooks, NodeClient, NodeClientConfig, NodeHooks, NodeMetricsProbe,
    ProviderConsoleDialer, RpcContext, WelcomeInfo, build_ws_tls_config, load_root_certs_from_pem,
    reconnect_backoff,
};
pub use protocol::{
    ArtifactRef, DEFAULT_ARTIFACT_CHUNK_BYTES, DEFAULT_MAX_PULL_FILE_BYTES,
    DEFAULT_STREAM_CREDIT_WINDOW, HANDSHAKE_TIMEOUT, HEARTBEAT_INTERVAL, ImageRef,
    LIVENESS_TIMEOUT, MAX_STREAM_CHUNK_BYTES, NodeCapabilities, NodeMessage, NodeRpcOp,
    NodeRpcResult, PROTOCOL_VERSION, RemoteCreateSpec, RpcError, RpcErrorCode, SeedSpec,
    StreamTarget, TCP_BRIDGE_ACCEPT_TIMEOUT, UploadGrant, UploadedArtifact, WsFrame,
    decode_stream_frame, encode_stream_frame,
};
pub use provider::RemoteProvider;
pub use session::{
    NodeSession, NodeSessionConfig, NodeSessionSnapshot, OpenedStream, RpcOptions, StreamEvent,
};
pub use ssrf::{
    SafeDnsResolver, build_download_client, build_download_client_with_user_agent,
    is_forbidden_hostname, is_forbidden_ip, validate_storage_origin, validate_url_syntax,
};
