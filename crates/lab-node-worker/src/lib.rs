//! Worker-side Testlab Protocol v2 runtime linked by `lab-node-bin` (and controller loopback
//! tests in `labd` `dev-dependencies`), intentionally carrying zero hypervisor
//! (`lab-libvirt`/`virt`), database (`sqlx`), web server (`axum`), or S3/R2 (`object_store`)
//! dependencies:
//!
//! - [`client`]: Generic worker [`NodeClient`] wrapping any `Arc<dyn lab_core::Provider>` +
//!   [`NodeMetricsProbe`] + [`ConsoleDialer`], with `backon` reconnect backoff, `--ca-cert`
//!   loading via `rustls-pki-types`, decoupled capacity probing, 75s liveness watchdog, and
//!   cooperative RPC cancellation/progress/log streaming.
//! - [`cache`]: Single-flight per-`sha256` node artifact cache, dual-client SSRF downloader,
//!   co-located `local_artifact_dir` reflink/hardlink/sparse-copy fast path, and safe LRU eviction.
//! - [`upload`]: Resumable 64 MiB worker artifact uploader (`PresignedMultipart` R2/S3 & `Chunked`
//!   `LocalFS`).
//! - [`seed`]: Node-local [`SeedSpec`] ISO generator (`0700` staging, `0640` ISO, secret-safe).
//! - [`archive`]: Cross-node uncompressed `.tar` (`tar >= 0.4.45`) archive pack/unpack with
//!   path-traversal, symlink/device rejection, and free-space preflight.
//! - [`artifacts`]: Composite [`ArtifactNodeHooks`] wiring artifact cache, uploader, `SeedSpec`
//!   builder, and `.tar` archive pack/unpack into worker RPCs.

pub mod archive;
pub mod artifacts;
pub mod cache;
pub mod client;
pub mod seed;
pub mod upload;

pub use archive::{
    ARCHIVE_MANIFEST_ENTRY, PackedArchive, UnpackedArchive, available_disk_bytes, pack_archive_dir,
    sanitize_tar_entry_path, unpack_archive_tar,
};
pub use artifacts::{ArtifactNodeHooks, BackingScanner, sweep_orphaned_staging};
pub use cache::{
    ArtifactCacheConfig, ArtifactClientConfig, ArtifactHttpClients, EvictionReport,
    LocalCloneMethod, NodeArtifactCache, SingleEvictionResult, SingleFlightLocks, TransferObserver,
    build_control_client, clone_local_artifact, copy_sparse, is_loopback_host, normalize_sha256,
    sha256_file, sha256_file_blocking, validate_origin_url,
};
pub use client::{
    ConsoleDialer, DefaultNodeHooks, NodeClient, NodeClientConfig, NodeHooks, NodeMetricsProbe,
    ProviderConsoleDialer, RpcContext, WelcomeInfo, adapt_tungstenite, build_ws_tls_config,
    current_target_triple, load_root_certs_from_pem, reconnect_backoff,
};
pub use lab_node_proto::protocol::{
    ApplyUpdateAck, ArtifactRef, DEFAULT_ARTIFACT_CHUNK_BYTES, DEFAULT_MAX_PULL_FILE_BYTES,
    DEFAULT_MAX_SCREENSHOT_BYTES, DEFAULT_STREAM_CREDIT_WINDOW, HANDSHAKE_TIMEOUT,
    HEARTBEAT_INTERVAL, ImageRef, LIVENESS_TIMEOUT, MAX_STREAM_CHUNK_BYTES,
    MIN_UPDATE_PROTOCOL_VERSION, NodeCapabilities, NodeMessage, NodeRpcOp, NodeRpcResult,
    PROTOCOL_VERSION, RemoteCreateSpec, RpcError, RpcErrorCode, SeedSpec, StagedUpdateInfo,
    StreamTarget, TCP_BRIDGE_ACCEPT_TIMEOUT, UploadGrant, UploadedArtifact, WorkerUpdateBootReport,
    WsFrame, decode_stream_frame, encode_stream_frame,
};
pub use seed::{
    IsoBuilder, MAX_SEED_FILES, MAX_SEED_TOTAL_BYTES, MAX_VOLUME_LABEL_LEN, XORRISO_HINT,
    XorrisoIsoBuilder, build_seed_iso, build_seed_iso_with, validate_seed_filename,
    validate_seed_spec, xorriso_available,
};
pub use upload::{DEFAULT_PARTS_BATCH_SIZE, UploadSpec, upload_artifact};
