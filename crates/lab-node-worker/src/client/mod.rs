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

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use backon::{BackoffBuilder as _, ExponentialBackoff, ExponentialBuilder};
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use lab_core::{LabError, LabResult, OsFamily, Provider, WorkerUpdateBootReport};
use lab_node_proto::protocol::{
    DEFAULT_STREAM_CREDIT_WINDOW, HEARTBEAT_INTERVAL, LIVENESS_TIMEOUT,
    MIN_UPDATE_PROTOCOL_VERSION, PROTOCOL_VERSION, WsFrame,
};
pub use lab_node_proto::{
    ConsoleDialer, DefaultNodeHooks, NodeHooks, NodeMetricsProbe, ProviderConsoleDialer,
    RpcContext, WelcomeInfo,
};
use tokio_tungstenite::tungstenite::Message as TungMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::cache::parse_retry_after_value;

pub use tls::{build_ws_tls_config, load_root_certs_from_pem};

const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const AUTH_FAILURE_MIN_BACKOFF: Duration = Duration::from_secs(30);
const AUTH_FAILURE_MAX_BACKOFF: Duration = Duration::from_secs(300);
const STABLE_SESSION_RESET: Duration = Duration::from_secs(30);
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

fn auth_failure_backoff() -> ExponentialBackoff {
    ExponentialBuilder::default()
        .with_min_delay(AUTH_FAILURE_MIN_BACKOFF)
        .with_max_delay(AUTH_FAILURE_MAX_BACKOFF)
        .with_jitter()
        .without_max_times()
        .build()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WsConnectOutcome {
    Connected,
    AuthRejected(u16),
    RateLimited(Option<Duration>),
    OtherError,
}

fn classify_ws_connect_error(err: &tokio_tungstenite::tungstenite::Error) -> WsConnectOutcome {
    let tokio_tungstenite::tungstenite::Error::Http(resp) = err else {
        return WsConnectOutcome::OtherError;
    };
    match resp.status().as_u16() {
        status @ (401 | 403) => WsConnectOutcome::AuthRejected(status),
        429 => {
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after_value);
            WsConnectOutcome::RateLimited(retry_after)
        }
        _ => WsConnectOutcome::OtherError,
    }
}

fn next_reconnect_wait(
    outcome: WsConnectOutcome,
    backoff: &mut ExponentialBackoff,
    auth_backoff: &mut ExponentialBackoff,
) -> Duration {
    match outcome {
        WsConnectOutcome::AuthRejected(_) => auth_backoff
            .next()
            .unwrap_or(AUTH_FAILURE_MAX_BACKOFF)
            .clamp(AUTH_FAILURE_MIN_BACKOFF, AUTH_FAILURE_MAX_BACKOFF),
        WsConnectOutcome::RateLimited(retry_after) => {
            let base = backoff.next().unwrap_or(MAX_BACKOFF);
            retry_after.map_or(base, |ra| base.max(ra))
        }
        WsConnectOutcome::Connected | WsConnectOutcome::OtherError => {
            backoff.next().unwrap_or(MAX_BACKOFF)
        }
    }
}

/// Canonical Rust release target triple for the currently compiled binary, if supported.
#[must_use]
pub const fn current_target_triple() -> Option<&'static str> {
    if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(all(target_arch = "aarch64", target_os = "linux")) {
        Some("aarch64-unknown-linux-gnu")
    } else if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_arch = "x86_64", target_os = "macos")) {
        Some("x86_64-apple-darwin")
    } else {
        None
    }
}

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
    /// Rust release target triple reported in `Hello.target_triple`.
    pub target_triple: Option<String>,
    /// Process-scoped ephemeral boot identifier reported in `Hello.boot_id`.
    pub boot_id: String,
    /// Minimum wire protocol version this worker can negotiate (`Hello.min_protocol_version`).
    pub min_protocol_version: u32,
    /// Maximum wire protocol version this worker can negotiate (`Hello.max_protocol_version`).
    pub max_protocol_version: u32,
    /// Optional static boot update report fallback when `NodeHooks::boot_update_report` returns `None`.
    pub update_report: Option<WorkerUpdateBootReport>,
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
            target_triple: current_target_triple().map(str::to_owned),
            boot_id: Uuid::new_v4().to_string(),
            min_protocol_version: MIN_UPDATE_PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            update_report: None,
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
        let mut auth_backoff = auth_failure_backoff();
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

            let outcome = match connected {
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
                    WsConnectOutcome::Connected
                }
                Ok(Err(e)) => {
                    let outcome = classify_ws_connect_error(&e);
                    let err_str = e.to_string();
                    match outcome {
                        WsConnectOutcome::AuthRejected(status) => {
                            tracing::warn!(
                                url = %self.config.server_url,
                                node_id = %self.config.node_id,
                                http_status = status,
                                "controller rejected node authentication; backing off before retrying"
                            );
                            self.hooks.on_connect_error(false, &err_str).await;
                        }
                        WsConnectOutcome::RateLimited(retry_after) => {
                            tracing::warn!(
                                url = %self.config.server_url,
                                node_id = %self.config.node_id,
                                retry_after_secs = retry_after.map(|d| d.as_secs()),
                                "controller rate-limited WebSocket connect (HTTP 429); backing off"
                            );
                            self.hooks.on_connect_error(true, &err_str).await;
                        }
                        WsConnectOutcome::Connected | WsConnectOutcome::OtherError => {
                            tracing::warn!(
                                url = %self.config.server_url,
                                node_id = %self.config.node_id,
                                error = %e,
                                "failed to connect to controller"
                            );
                            self.hooks.on_connect_error(true, &err_str).await;
                        }
                    }
                    outcome
                }
                Err(_) => {
                    tracing::warn!(
                        url = %self.config.server_url,
                        node_id = %self.config.node_id,
                        timeout_secs = WS_CONNECT_TIMEOUT.as_secs(),
                        "timed out connecting to controller"
                    );
                    self.hooks
                        .on_connect_error(true, "timed out connecting to controller")
                        .await;
                    WsConnectOutcome::OtherError
                }
            };

            if shutdown.is_cancelled() {
                break;
            }

            if outcome == WsConnectOutcome::Connected && started.elapsed() >= STABLE_SESSION_RESET {
                backoff = reconnect_backoff();
                auth_backoff = auth_failure_backoff();
            }
            let wait = next_reconnect_wait(outcome, &mut backoff, &mut auth_backoff);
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
    let bearer = Zeroizing::new(format!("Bearer {token}"));
    let mut auth_val = HeaderValue::from_str(&bearer)
        .map_err(|e| LabError::invalid(format!("Invalid node token header value: {e}"), None))?;
    auth_val.set_sensitive(true);
    headers.insert("Authorization", auth_val);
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
        let mut cf_secret = HeaderValue::from_str(csec).map_err(|e| {
            LabError::invalid(format!("Invalid CF-Access-Client-Secret header: {e}"), None)
        })?;
        cf_secret.set_sensitive(true);
        headers.insert("CF-Access-Client-Secret", cf_secret);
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

    #[test]
    fn build_ws_request_marks_auth_headers_sensitive() {
        let cf = (
            "client-id-123".to_owned(),
            Zeroizing::new("super-secret-cf".to_owned()),
        );
        let req =
            build_ws_request("wss://testlab.example/api/node/ws", "tok-abc", Some(&cf)).unwrap();
        assert!(
            req.headers()
                .get("Authorization")
                .is_some_and(HeaderValue::is_sensitive)
        );
        assert!(
            req.headers()
                .get("CF-Access-Client-Secret")
                .is_some_and(HeaderValue::is_sensitive)
        );
        assert!(
            !req.headers()
                .get("CF-Access-Client-Id")
                .is_some_and(HeaderValue::is_sensitive)
        );
    }

    #[test]
    fn ws_connect_error_classification_and_backoff_hardening() {
        use tokio_tungstenite::tungstenite::Error as TungError;
        use tokio_tungstenite::tungstenite::http::Response as HttpResponse;

        let resp_401 = HttpResponse::builder().status(401).body(None).unwrap();
        assert_eq!(
            classify_ws_connect_error(&TungError::Http(Box::new(resp_401))),
            WsConnectOutcome::AuthRejected(401)
        );

        let resp_403 = HttpResponse::builder().status(403).body(None).unwrap();
        assert_eq!(
            classify_ws_connect_error(&TungError::Http(Box::new(resp_403))),
            WsConnectOutcome::AuthRejected(403)
        );

        let resp_429 = HttpResponse::builder()
            .status(429)
            .header("Retry-After", "45")
            .body(None)
            .unwrap();
        assert_eq!(
            classify_ws_connect_error(&TungError::Http(Box::new(resp_429))),
            WsConnectOutcome::RateLimited(Some(Duration::from_secs(45)))
        );

        let resp_429_capped = HttpResponse::builder()
            .status(429)
            .header("Retry-After", "999")
            .body(None)
            .unwrap();
        assert_eq!(
            classify_ws_connect_error(&TungError::Http(Box::new(resp_429_capped))),
            WsConnectOutcome::RateLimited(Some(Duration::from_secs(60)))
        );

        let resp_503 = HttpResponse::builder().status(503).body(None).unwrap();
        assert_eq!(
            classify_ws_connect_error(&TungError::Http(Box::new(resp_503))),
            WsConnectOutcome::OtherError
        );

        // Auth-failure backoff stays strictly within [30s, 5m].
        let mut normal = reconnect_backoff();
        let mut auth = auth_failure_backoff();
        for _ in 0..8 {
            let wait =
                next_reconnect_wait(WsConnectOutcome::AuthRejected(401), &mut normal, &mut auth);
            assert!(wait >= AUTH_FAILURE_MIN_BACKOFF, "got {wait:?}");
            assert!(wait <= AUTH_FAILURE_MAX_BACKOFF, "got {wait:?}");
        }

        // 429 honors Retry-After when it exceeds the current exponential backoff delay.
        let mut normal2 = reconnect_backoff();
        let mut auth2 = auth_failure_backoff();
        let wait = next_reconnect_wait(
            WsConnectOutcome::RateLimited(Some(Duration::from_secs(45))),
            &mut normal2,
            &mut auth2,
        );
        assert!(wait >= Duration::from_secs(45), "got {wait:?}");
    }
}
