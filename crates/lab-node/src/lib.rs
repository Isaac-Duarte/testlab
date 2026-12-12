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
//! - [`cache`]: Single-flight per-`sha256` node artifact cache, dual-client SSRF downloader,
//!   co-located `local_artifact_dir` reflink/hardlink/sparse-copy fast path, and safe LRU eviction.
//! - [`upload`]: Resumable 64 MiB worker artifact uploader (`PresignedMultipart` R2/S3 & `Chunked`
//!   `LocalFS`).
//! - [`seed`]: Node-local [`SeedSpec`] ISO generator (`0700` staging, `0640` ISO, secret-safe).
//! - [`archive`]: Cross-node uncompressed `.tar` (`tar >= 0.4.45`) archive pack/unpack with
//!   path-traversal, symlink/device rejection, and free-space preflight.
//! - [`fsutil`]: Shared worker filesystem helpers (`statvfs` disk probes, private `0700`/`0600`
//!   dir/file creation, Unix permissions, `.part` paths, `sync_and_rename`).
//! - [`process`]: Bounded, timeout-enforced async subprocess runner with `.kill_on_drop(true)`.

pub mod archive;
pub mod bridge;
pub mod cache;
pub mod client;
pub mod fsutil;
pub mod process;
pub mod protocol;
pub mod provider;
pub mod seed;
pub mod session;
pub mod ssrf;
pub mod upload;

pub use archive::{
    ARCHIVE_MANIFEST_ENTRY, PackedArchive, UnpackedArchive, available_disk_bytes, pack_archive_dir,
    sanitize_tar_entry_path, unpack_archive_tar,
};
pub use bridge::TcpBridge;
pub use cache::{
    ArtifactCacheConfig, ArtifactClientConfig, ArtifactHttpClients, EvictionReport,
    LocalCloneMethod, NodeArtifactCache, SingleFlightLocks, TransferObserver, build_control_client,
    clone_local_artifact, copy_sparse, is_loopback_host, normalize_sha256, sha256_file,
    sha256_file_blocking, validate_origin_url,
};
pub use client::{
    ConsoleDialer, DefaultNodeHooks, NodeClient, NodeClientConfig, NodeHooks, NodeMetricsProbe,
    ProviderConsoleDialer, RpcContext, WelcomeInfo, build_ws_tls_config, load_root_certs_from_pem,
    reconnect_backoff,
};
pub use protocol::{
    ArtifactRef, DEFAULT_ARTIFACT_CHUNK_BYTES, DEFAULT_MAX_PULL_FILE_BYTES,
    DEFAULT_MAX_SCREENSHOT_BYTES, DEFAULT_STREAM_CREDIT_WINDOW, HANDSHAKE_TIMEOUT,
    HEARTBEAT_INTERVAL, ImageRef, LIVENESS_TIMEOUT, MAX_STREAM_CHUNK_BYTES, NodeCapabilities,
    NodeMessage, NodeRpcOp, NodeRpcResult, PROTOCOL_VERSION, RemoteCreateSpec, RpcError,
    RpcErrorCode, SeedSpec, StreamTarget, TCP_BRIDGE_ACCEPT_TIMEOUT, UploadGrant, UploadedArtifact,
    WsFrame, decode_stream_frame, encode_stream_frame,
};
pub use provider::RemoteProvider;
pub use seed::{
    IsoBuilder, MAX_SEED_FILES, MAX_SEED_TOTAL_BYTES, MAX_VOLUME_LABEL_LEN, XORRISO_HINT,
    XorrisoIsoBuilder, build_seed_iso, build_seed_iso_with, validate_seed_filename,
    validate_seed_spec, xorriso_available,
};
pub use session::{
    NodeSession, NodeSessionConfig, NodeSessionSnapshot, OpenedStream, RpcOptions, StreamEvent,
    StreamReader, StreamWriter,
};
pub use ssrf::{
    SafeDnsResolver, build_download_client, build_download_client_with_user_agent,
    is_disallowed_guest_ip, is_forbidden_hostname, is_forbidden_ip, validate_storage_origin,
    validate_url_syntax,
};
pub use upload::{DEFAULT_PARTS_BATCH_SIZE, UploadSpec, upload_artifact};
