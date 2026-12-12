//! Generic Protocol v2 worker client ([`NodeClient`]) wrapping any `Arc<dyn Provider>` +
//! [`NodeMetricsProbe`] + [`ConsoleDialer`].
//!
//! Connects outbound to `labd` over `wss://` (or loopback `ws://`) with `backon` jittered
//! exponential reconnect backoff, optional custom TLS root CAs (`--ca-cert`) via
//! `rustls-pki-types`, decoupled capacity probing, 75s inbound-activity / `Pong` watchdog,
//! priority control lane (`biased;`), per-stream credit flow control, and cooperative
//! `RpcCancel`/`RpcProgress`/`RpcLog` streaming.

mod rpc;
mod session;
mod streams;
mod tls;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use backon::{BackoffBuilder as _, ExponentialBackoff, ExponentialBuilder};
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use lab_core::{
    ConsoleProtocol, ConsoleScope, LabError, LabResult, MachineExport, NodeCapacity, OsFamily,
    Provider,
};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as TungMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

pub use tls::{build_ws_tls_config, load_root_certs_from_pem};

use crate::protocol::{
    ArtifactRef, DEFAULT_STREAM_CREDIT_WINDOW, HEARTBEAT_INTERVAL, ImageRef, LIVENESS_TIMEOUT,
    NodeCapabilities, NodeMessage, RemoteCreateSpec, RpcError, UploadGrant, UploadedArtifact,
    WsFrame,
};
use crate::session::{send_json, try_send_json};

const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const STABLE_SESSION_RESET: Duration = Duration::from_secs(30);
const CONSOLE_DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum UTF-8 byte length of a WebSocket Close frame reason (RFC 6455: 125 - 2 byte code).
const MAX_WS_CLOSE_REASON_BYTES: usize = 123;

/// Build the jittered exponential reconnect backoff iterator powered by `backon`.
pub fn reconnect_backoff() -> ExponentialBackoff {
    ExponentialBuilder::default()
        .with_min_delay(INITIAL_BACKOFF)
        .with_max_delay(MAX_BACKOFF)
        .with_jitter()
        .without_max_times()
        .build()
}

/// Host hardware capacity and dynamic capability probe implemented by each worker platform.
#[async_trait]
pub trait NodeMetricsProbe: Send + Sync {
    /// Sample current hardware capacity (CPU, RAM, disk, running VM count, cached images).
    async fn sample_capacity(&self, effective_max_vms: Option<u32>) -> NodeCapacity;

    /// Probe dynamic runtime capabilities (e.g. `CAP_NET_ADMIN` for `net_slow_tc`).
    async fn probe_capabilities(&self) -> NodeCapabilities {
        NodeCapabilities::default()
    }
}

/// SSRF-safe console target dialer on the worker node (§3.3).
///
/// The controller never passes `(host, port)`. Implementations verify VM ownership and resolve
/// the authoritative local graphics listener or guest IP/port directly from hypervisor state.
#[async_trait]
pub trait ConsoleDialer: Send + Sync {
    /// Resolve and dial the authoritative console TCP socket for `(backend_ref, protocol)`.
    async fn dial_console(
        &self,
        backend_ref: &str,
        protocol: ConsoleProtocol,
    ) -> Result<TcpStream, RpcError>;
}

/// Default [`ConsoleDialer`] that resolves console endpoints strictly from `Provider::consoles`,
/// verifies `HostLoopback` targets are loopback-only, and dials the authoritative socket.
pub struct ProviderConsoleDialer {
    provider: Arc<dyn Provider>,
}

impl ProviderConsoleDialer {
    pub fn new(provider: Arc<dyn Provider>) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl ConsoleDialer for ProviderConsoleDialer {
    async fn dial_console(
        &self,
        backend_ref: &str,
        protocol: ConsoleProtocol,
    ) -> Result<TcpStream, RpcError> {
        let endpoints = self
            .provider
            .consoles(backend_ref)
            .await
            .map_err(RpcError::from)?;
        let ep = endpoints
            .into_iter()
            .find(|e| e.protocol == protocol)
            .ok_or_else(|| {
                RpcError::conflict(
                    format!("{backend_ref} has no active {protocol:?} console endpoint"),
                    Some("Ensure the machine is running and supports this console protocol."),
                )
            })?;

        let ip: IpAddr = ep.host.parse().map_err(|_| {
            RpcError::invalid(
                format!("Hypervisor reported non-IP console host {:?}", ep.host),
                None,
            )
        })?;
        match ep.scope {
            ConsoleScope::HostLoopback => {
                let is_loopback = match ip {
                    IpAddr::V4(v4) => v4.is_loopback(),
                    IpAddr::V6(v6) => {
                        v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
                    }
                };
                if !is_loopback {
                    return Err(RpcError::invalid(
                        "Refusing to dial non-loopback HostLoopback console endpoint",
                        None,
                    ));
                }
            }
            ConsoleScope::GuestNetwork => {
                if crate::ssrf::is_disallowed_guest_ip(ip) {
                    return Err(RpcError::invalid(
                        format!("Refusing to dial disallowed GuestNetwork console IP {ip}"),
                        None,
                    ));
                }
            }
        }

        let addr = SocketAddr::new(ip, ep.port);
        match tokio::time::timeout(CONSOLE_DIAL_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                Ok(stream)
            }
            Ok(Err(e)) => Err(RpcError::backend(
                format!("Couldn't connect to console socket for {backend_ref}: {e}"),
                None,
            )),
            Err(_) => Err(RpcError::timeout(
                format!("Timed out connecting to console socket for {backend_ref}"),
                None,
            )),
        }
    }
}

/// Handshake metadata delivered by `labd` in [`NodeMessage::Welcome`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeInfo {
    pub labd_instance_id: String,
    pub effective_max_vms: Option<u32>,
    pub memory_reserve_mib: u64,
    pub artifact_chunk_bytes: u64,
    pub artifact_storage_origin: Option<String>,
}

/// Cooperative cancellation and live progress/log streaming handle for an in-flight worker RPC.
#[derive(Clone)]
pub struct RpcContext {
    rpc_id: u64,
    control_tx: mpsc::Sender<WsFrame>,
    cancel: CancellationToken,
}

impl RpcContext {
    pub(super) fn new(
        rpc_id: u64,
        control_tx: mpsc::Sender<WsFrame>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            rpc_id,
            control_tx,
            cancel,
        }
    }

    /// RPC correlation identifier.
    pub const fn rpc_id(&self) -> u64 {
        self.rpc_id
    }

    /// Cancellation token tripped by `NodeMessage::RpcCancel` or session disconnect.
    pub const fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Returns `true` if cancellation was requested for this RPC.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Emit a streaming [`NodeMessage::RpcProgress`] (`0.0..=1.0`) update to `labd`.
    pub async fn progress(&self, progress: f32) {
        let _ = send_json(
            &self.control_tx,
            &NodeMessage::RpcProgress {
                id: self.rpc_id,
                progress: progress.clamp(0.0, 1.0),
            },
        )
        .await;
    }

    /// Best-effort non-blocking progress emit for synchronous [`lab_core::ProgressFn`] callbacks.
    pub fn try_progress(&self, progress: f32) {
        try_send_json(
            &self.control_tx,
            &NodeMessage::RpcProgress {
                id: self.rpc_id,
                progress: progress.clamp(0.0, 1.0),
            },
        );
    }

    /// Emit a streaming [`NodeMessage::RpcLog`] line to `labd`.
    pub async fn log(&self, message: impl Into<String>) {
        let _ = send_json(
            &self.control_tx,
            &NodeMessage::RpcLog {
                id: self.rpc_id,
                message: message.into(),
            },
        )
        .await;
    }

    /// Best-effort non-blocking log emit.
    pub fn try_log(&self, message: impl Into<String>) {
        try_send_json(
            &self.control_tx,
            &NodeMessage::RpcLog {
                id: self.rpc_id,
                message: message.into(),
            },
        );
    }
}

/// Optional worker hooks for `Welcome` initialization (e.g. ADR-0003 `labd_instance_id` binding),
/// distributed artifact operations, and custom progress/cancellation-aware creation.
#[async_trait]
pub trait NodeHooks: Send + Sync {
    /// Called immediately after receiving `Welcome` and before any RPC is dispatched.
    ///
    /// Returning `Err` aborts the session before admitting hypervisor RPCs.
    async fn on_welcome(&self, _welcome: &WelcomeInfo) -> Result<(), RpcError> {
        Ok(())
    }

    /// Optional custom handler for `NodeRpcOp::Create` (e.g. resolving `ImageRef::Artifact` and
    /// building `SeedSpec` locally with progress/logs/cancellation). Return `Ok(None)` to fall
    /// back to `Provider::create`.
    async fn create_remote(
        &self,
        _spec: &RemoteCreateSpec,
        _ctx: &RpcContext,
    ) -> Result<Option<String>, RpcError> {
        Ok(None)
    }

    async fn ensure_image(&self, _image: &ImageRef, _ctx: &RpcContext) -> Result<(), RpcError> {
        Err(RpcError::unsupported("Image cache pre-warming", None))
    }

    async fn flatten_and_upload(
        &self,
        _backend_ref: &str,
        _upload: &UploadGrant,
        _ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        Err(RpcError::unsupported(
            "Distributed flatten and upload",
            None,
        ))
    }

    async fn export_and_upload(
        &self,
        _backend_ref: &str,
        _upload: &UploadGrant,
        _ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        Err(RpcError::unsupported("Distributed archive export", None))
    }

    async fn import_from_artifact(
        &self,
        _export: &MachineExport,
        _artifact: &ArtifactRef,
        _base_image: Option<&ImageRef>,
        _ctx: &RpcContext,
    ) -> Result<String, RpcError> {
        Err(RpcError::unsupported("Distributed archive import", None))
    }
}

/// Default no-op [`NodeHooks`] implementation.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultNodeHooks;

#[async_trait]
impl NodeHooks for DefaultNodeHooks {}

/// Static identity and connection configuration for [`NodeClient`].
#[derive(Clone)]
pub struct NodeClientConfig {
    /// Controller WebSocket URL (`wss://<server>/api/node/ws` or loopback `ws://...`).
    pub server_url: String,
    /// Persistent node identifier matching the controller DB row.
    pub node_id: String,
    /// Human-friendly display name reported in `Hello`.
    pub node_name: String,
    /// Worker binary version string (semver) reported in `Hello.node_version`.
    pub node_version: String,
    /// CPU architecture string (`"x86_64"`, `"aarch64"`).
    pub arch: String,
    /// Operating systems this worker can run.
    pub supported_os: Vec<OsFamily>,
    /// Bearer node token (`labnode_<8hex>_<secret>`), zeroized on drop.
    pub token: Zeroizing<String>,
    /// Optional Cloudflare Access Service Token `(client_id, client_secret)`.
    pub cf_service_token: Option<(String, Zeroizing<String>)>,
    /// Optional custom PEM CA certificate path (`--ca-cert`) for TLS verification.
    pub ca_cert: Option<PathBuf>,
    /// Optional local max VM cap hint (`None` = unlimited).
    pub max_vms: Option<u32>,
    /// Directory for private `0600` file-transfer staging files.
    pub staging_dir: PathBuf,
    /// Heartbeat and WS Ping interval (defaults to 25s).
    pub heartbeat_interval: Duration,
    /// Node-side inbound liveness timeout (defaults to 75s).
    pub liveness_timeout: Duration,
    /// Per-stream credit window in bytes (defaults to 2 MiB).
    pub stream_credit_window: u32,
}

impl NodeClientConfig {
    /// Construct a [`NodeClientConfig`] with Protocol v2 defaults.
    pub fn new(
        server_url: impl Into<String>,
        node_id: impl Into<String>,
        node_name: impl Into<String>,
        token: impl Into<String>,
        supported_os: Vec<OsFamily>,
    ) -> Self {
        Self {
            server_url: server_url.into(),
            node_id: node_id.into(),
            node_name: node_name.into(),
            node_version: env!("CARGO_PKG_VERSION").to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            supported_os,
            token: Zeroizing::new(token.into()),
            cf_service_token: None,
            ca_cert: None,
            max_vms: None,
            staging_dir: std::env::temp_dir().join("lab-node-xfer"),
            heartbeat_interval: HEARTBEAT_INTERVAL,
            liveness_timeout: LIVENESS_TIMEOUT,
            stream_credit_window: DEFAULT_STREAM_CREDIT_WINDOW,
        }
    }
}

/// Generic Protocol v2 worker client wrapping any `Arc<dyn Provider>` + [`NodeMetricsProbe`] +
/// [`ConsoleDialer`].
pub struct NodeClient {
    config: NodeClientConfig,
    provider: Arc<dyn Provider>,
    metrics: Arc<dyn NodeMetricsProbe>,
    console_dialer: Arc<dyn ConsoleDialer>,
    hooks: Arc<dyn NodeHooks>,
}

impl NodeClient {
    /// Construct a new [`NodeClient`] with default [`DefaultNodeHooks`].
    pub fn new(
        config: NodeClientConfig,
        provider: Arc<dyn Provider>,
        metrics: Arc<dyn NodeMetricsProbe>,
        console_dialer: Arc<dyn ConsoleDialer>,
    ) -> Self {
        Self {
            config,
            provider,
            metrics,
            console_dialer,
            hooks: Arc::new(DefaultNodeHooks),
        }
    }

    /// Attach custom [`NodeHooks`] for `Welcome` binding and distributed artifact ops.
    #[must_use]
    pub fn with_hooks(mut self, hooks: Arc<dyn NodeHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Drive a single Protocol v2 WebSocket session over any transport-agnostic [`WsFrame`]
    /// `Stream + Sink` (used by both production WSS connections and loopback/in-memory tests).
    pub async fn run_session<S, E>(&self, ws: S, shutdown: CancellationToken) -> Result<(), String>
    where
        S: Stream<Item = Result<WsFrame, E>> + Sink<WsFrame, Error = E> + Unpin + Send,
        E: std::fmt::Display + Send,
    {
        session::run_session(
            ws,
            &self.config,
            &self.provider,
            &self.metrics,
            &self.console_dialer,
            &self.hooks,
            shutdown,
        )
        .await
    }

    /// Connect outbound to `config.server_url` and keep reconnecting with `backon` jittered
    /// exponential backoff until `shutdown` is cancelled.
    pub async fn run_forever(&self, shutdown: CancellationToken) -> LabResult<()> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let tls_connector = match &self.config.ca_cert {
            Some(path) => {
                let tls_cfg = build_ws_tls_config(path)?;
                Some(tokio_tungstenite::Connector::Rustls(tls_cfg))
            }
            None => None,
        };

        let mut backoff = reconnect_backoff();
        loop {
            if shutdown.is_cancelled() {
                break;
            }

            let started = Instant::now();
            let req = build_ws_request(
                &self.config.server_url,
                &self.config.token,
                self.config.cf_service_token.as_ref(),
            )?;
            tracing::info!(
                url = %self.config.server_url,
                node_id = %self.config.node_id,
                "connecting to controller"
            );

            let connect_fut = async {
                match &tls_connector {
                    Some(conn) => {
                        tokio_tungstenite::connect_async_tls_with_config(
                            req,
                            None,
                            false,
                            Some(conn.clone()),
                        )
                        .await
                    }
                    None => tokio_tungstenite::connect_async(req).await,
                }
            };
            let connected = tokio::select! {
                () = shutdown.cancelled() => break,
                res = tokio::time::timeout(WS_CONNECT_TIMEOUT, connect_fut) => res,
            };

            match connected {
                Ok(Ok((ws, _resp))) => {
                    tracing::info!(
                        url = %self.config.server_url,
                        node_id = %self.config.node_id,
                        "WebSocket connected to controller"
                    );
                    let adapted = adapt_tungstenite(ws);
                    match self.run_session(adapted, shutdown.clone()).await {
                        Ok(()) => {
                            tracing::info!(node_id = %self.config.node_id, "node session ended cleanly");
                        }
                        Err(e) => {
                            tracing::warn!(node_id = %self.config.node_id, error = %e, "node session ended with error");
                        }
                    }
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        url = %self.config.server_url,
                        node_id = %self.config.node_id,
                        error = %e,
                        "failed to connect to controller"
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        url = %self.config.server_url,
                        node_id = %self.config.node_id,
                        timeout_secs = WS_CONNECT_TIMEOUT.as_secs(),
                        "timed out connecting to controller"
                    );
                }
            }

            if shutdown.is_cancelled() {
                break;
            }

            if started.elapsed() >= STABLE_SESSION_RESET {
                backoff = reconnect_backoff();
            }
            let wait = backoff.next().unwrap_or(MAX_BACKOFF);
            tracing::info!(
                node_id = %self.config.node_id,
                retry_secs = wait.as_secs_f32(),
                "reconnecting to controller"
            );
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = shutdown.cancelled() => break,
            }
        }

        Ok(())
    }
}

fn build_ws_request(
    url: &str,
    token: &str,
    cf_token: Option<&(String, Zeroizing<String>)>,
) -> LabResult<tokio_tungstenite::tungstenite::http::Request<()>> {
    let mut req = url.into_client_request().map_err(|e| {
        LabError::invalid(
            format!("Invalid controller WebSocket URL '{url}': {e}"),
            Some("Use a wss:// (or loopback ws://) URL pointing to /api/node/ws."),
        )
    })?;
    let headers = req.headers_mut();
    headers.insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {token}")).map_err(|e| {
            LabError::invalid(format!("Invalid node token header value: {e}"), None)
        })?,
    );
    headers.insert(
        "User-Agent",
        HeaderValue::from_static(concat!("lab-node/", env!("CARGO_PKG_VERSION"))),
    );
    if let Some((cid, csec)) = cf_token {
        headers.insert(
            "CF-Access-Client-Id",
            HeaderValue::from_str(cid).map_err(|e| {
                LabError::invalid(format!("Invalid CF-Access-Client-Id header: {e}"), None)
            })?,
        );
        headers.insert(
            "CF-Access-Client-Secret",
            HeaderValue::from_str(csec).map_err(|e| {
                LabError::invalid(format!("Invalid CF-Access-Client-Secret header: {e}"), None)
            })?,
        );
    }
    Ok(req)
}

/// Adapt any `tokio_tungstenite::WebSocketStream` into a zero-copy [`WsFrame`] `Stream + Sink`.
pub fn adapt_tungstenite<S>(
    ws: tokio_tungstenite::WebSocketStream<S>,
) -> impl Stream<Item = Result<WsFrame, tokio_tungstenite::tungstenite::Error>>
+ Sink<WsFrame, Error = tokio_tungstenite::tungstenite::Error>
+ Unpin
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (sink, stream) = ws.split();
    let mapped_sink = sink.with(|f: WsFrame| {
        futures_util::future::ready(Ok::<_, tokio_tungstenite::tungstenite::Error>(match f {
            WsFrame::Text(t) => TungMessage::Text(t.into()),
            WsFrame::Binary(b) => TungMessage::Binary(b),
            WsFrame::Ping(p) => TungMessage::Ping(p),
            WsFrame::Pong(p) => TungMessage::Pong(p),
            WsFrame::Close(reason) => TungMessage::Close(reason.map(|r| {
                tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code:
                        tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
                    reason: truncate_close_reason(&r).into(),
                }
            })),
        }))
    });
    let mapped_stream = stream.filter_map(|item| {
        futures_util::future::ready(match item {
            Ok(TungMessage::Text(t)) => Some(Ok(WsFrame::Text(t.to_string()))),
            Ok(TungMessage::Binary(b)) => Some(Ok(WsFrame::Binary(b))),
            Ok(TungMessage::Ping(p)) => Some(Ok(WsFrame::Ping(p))),
            Ok(TungMessage::Pong(p)) => Some(Ok(WsFrame::Pong(p))),
            Ok(TungMessage::Close(frame)) => {
                Some(Ok(WsFrame::Close(frame.map(|c| c.reason.to_string()))))
            }
            Ok(TungMessage::Frame(_)) => None,
            Err(e) => Some(Err(e)),
        })
    });
    Combined {
        sink: mapped_sink,
        stream: mapped_stream,
    }
}

struct Combined<Si, St> {
    sink: Si,
    stream: St,
}

impl<Si: Unpin, St: Unpin> Unpin for Combined<Si, St> {}

impl<Si: Unpin, St: Stream + Unpin> Stream for Combined<Si, St> {
    type Item = St::Item;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_next(cx)
    }
}

impl<Si: Sink<WsFrame> + Unpin, St: Unpin> Sink<WsFrame> for Combined<Si, St> {
    type Error = Si::Error;

    fn poll_ready(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.get_mut().sink).poll_ready(cx)
    }

    fn start_send(self: std::pin::Pin<&mut Self>, item: WsFrame) -> Result<(), Self::Error> {
        std::pin::Pin::new(&mut self.get_mut().sink).start_send(item)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.get_mut().sink).poll_flush(cx)
    }

    fn poll_close(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::pin::Pin::new(&mut self.get_mut().sink).poll_close(cx)
    }
}

fn truncate_close_reason(reason: &str) -> &str {
    if reason.len() <= MAX_WS_CLOSE_REASON_BYTES {
        return reason;
    }
    let mut end = MAX_WS_CLOSE_REASON_BYTES;
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    &reason[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::{
        ConsoleEndpoint, CreateSpec, DiscoveredMachine, ExecOutput, MachineState, ProviderKind,
        Snapshot,
    };

    struct StaticConsoleProvider {
        endpoints: Vec<ConsoleEndpoint>,
    }

    #[async_trait]
    impl Provider for StaticConsoleProvider {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Libvirt
        }
        async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
            Ok(vec![])
        }
        async fn state(&self, _r: &str) -> LabResult<MachineState> {
            Ok(MachineState::Running)
        }
        async fn create(&self, _spec: &CreateSpec) -> LabResult<String> {
            Err(LabError::unsupported("create"))
        }
        async fn start(&self, _r: &str) -> LabResult<()> {
            Err(LabError::unsupported("start"))
        }
        async fn stop(&self, _r: &str, _f: bool) -> LabResult<()> {
            Err(LabError::unsupported("stop"))
        }
        async fn reboot(&self, _r: &str) -> LabResult<()> {
            Err(LabError::unsupported("reboot"))
        }
        async fn delete(&self, _r: &str) -> LabResult<()> {
            Err(LabError::unsupported("delete"))
        }
        async fn snapshots(&self, _r: &str) -> LabResult<Vec<Snapshot>> {
            Ok(vec![])
        }
        async fn snapshot(&self, _r: &str, _n: &str, _d: &str) -> LabResult<()> {
            Err(LabError::unsupported("snapshot"))
        }
        async fn revert(&self, _r: &str, _n: &str) -> LabResult<()> {
            Err(LabError::unsupported("revert"))
        }
        async fn delete_snapshot(&self, _r: &str, _n: &str) -> LabResult<()> {
            Err(LabError::unsupported("delete_snapshot"))
        }
        async fn consoles(&self, _r: &str) -> LabResult<Vec<ConsoleEndpoint>> {
            Ok(self.endpoints.clone())
        }
        async fn ip_address(&self, _r: &str) -> LabResult<Option<String>> {
            Ok(None)
        }
        async fn exec(
            &self,
            _r: &str,
            _p: &str,
            _a: &[String],
            _t: Option<Duration>,
        ) -> LabResult<ExecOutput> {
            Err(LabError::unsupported("exec"))
        }
        async fn push_file(&self, _r: &str, _l: &std::path::Path, _g: &str) -> LabResult<u64> {
            Err(LabError::unsupported("push_file"))
        }
        async fn pull_file(&self, _r: &str, _g: &str, _l: &std::path::Path) -> LabResult<u64> {
            Err(LabError::unsupported("pull_file"))
        }
    }

    #[tokio::test]
    async fn provider_console_dialer_rejects_disallowed_guest_network_ips() {
        for bad_ip in [
            "127.0.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0.0.0.0",
        ] {
            let provider = Arc::new(StaticConsoleProvider {
                endpoints: vec![ConsoleEndpoint {
                    protocol: ConsoleProtocol::Ssh,
                    host: bad_ip.to_owned(),
                    port: 22,
                    username: None,
                    password: None,
                    scope: ConsoleScope::GuestNetwork,
                }],
            });
            let dialer = ProviderConsoleDialer::new(provider);
            let err = dialer
                .dial_console("vm-1", ConsoleProtocol::Ssh)
                .await
                .unwrap_err();
            assert_eq!(
                err.code,
                crate::protocol::RpcErrorCode::Invalid,
                "expected Invalid for guest IP {bad_ip}, got {err:?}"
            );
        }
    }

    #[test]
    fn truncate_close_reason_respects_rfc6455_utf8_boundary() {
        let short = "node shutting down";
        assert_eq!(truncate_close_reason(short), short);
        let long = "é".repeat(100);
        let truncated = truncate_close_reason(&long);
        assert!(truncated.len() <= MAX_WS_CLOSE_REASON_BYTES);
        assert_eq!(truncated.len() % 2, 0);
    }

    #[test]
    fn backon_reconnect_backoff_grows_within_bounds() {
        let mut backoff = reconnect_backoff();
        let delays: Vec<Duration> = (0..10).filter_map(|_| backoff.next()).collect();
        assert_eq!(delays.len(), 10);
        for d in &delays {
            assert!(*d >= INITIAL_BACKOFF, "got {d:?}");
            // backon adds random jitter in [0, current_delay) to the capped base delay.
            assert!(*d <= MAX_BACKOFF * 2, "got {d:?}");
        }
        // Later delays should reach at least MAX_BACKOFF (base delay cap).
        assert!(delays[9] >= MAX_BACKOFF);
    }
}
