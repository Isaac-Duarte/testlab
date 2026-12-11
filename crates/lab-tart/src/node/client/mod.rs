//! Outbound WebSocket client for `lab-tart-node`.
//!
//! Connects outbound to `labd` over `wss://` with Cloudflare Access Service Token headers and
//! `Authorization: Bearer <node-token>`, sends 25s heartbeats + WebSocket pings to beat
//! Cloudflare's 100s idle timeout, dispatches RPCs concurrently, and relays local VNC TCP
//! sockets and VirtioFS-backed guest file transfers over multiplexed binary frames.

mod rpc;
mod session;
mod streams;

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio_tungstenite::tungstenite::Message as TungMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_util::sync::CancellationToken;

pub use session::{run_session, run_session_with_timeouts};

use crate::node::config::NodeConfig;
use crate::node::metrics::HostMetrics;
use crate::node::runner::TartRunner;
use crate::protocol::WsFrame;

const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const STABLE_SESSION_RESET: Duration = Duration::from_secs(30);

/// Connect to `labd` and keep reconnecting with exponential backoff + jitter until `shutdown`.
pub async fn run_forever(
    config: NodeConfig,
    runner: Arc<dyn TartRunner>,
    metrics: Arc<dyn HostMetrics>,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    // Ensure rustls has aws-lc-rs installed as its process-wide crypto provider.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let token = config.resolve_token()?;
    let cf_token = config.resolve_cf_service_token()?;

    for img in &config.pre_pull {
        tracing::info!(image = %img, "pre-pulling Tart OCI base image");
        if let Err(e) = runner.pre_pull(img).await {
            tracing::warn!(image = %img, error = %e.message, "pre-pull failed; continuing");
        }
    }

    let mut backoff = INITIAL_BACKOFF;
    loop {
        if shutdown.is_cancelled() {
            break;
        }

        let started = Instant::now();
        let req = build_ws_request(&config.server_url, &token, cf_token.as_ref())?;
        tracing::info!(url = %config.server_url, node_id = %config.node_id, "connecting to labd");

        match tokio_tungstenite::connect_async(req).await {
            Ok((ws, _resp)) => {
                tracing::info!(url = %config.server_url, "WebSocket connected to labd");
                let adapted = adapt_tungstenite(ws);
                match run_session(
                    adapted,
                    &config,
                    runner.clone(),
                    metrics.clone(),
                    shutdown.clone(),
                )
                .await
                {
                    Ok(()) => tracing::info!("node session ended cleanly"),
                    Err(e) => tracing::warn!(error = %e, "node session ended with error"),
                }
            }
            Err(e) => {
                tracing::warn!(url = %config.server_url, error = %e, "failed to connect to labd");
            }
        }

        if shutdown.is_cancelled() {
            break;
        }

        if started.elapsed() >= STABLE_SESSION_RESET {
            backoff = INITIAL_BACKOFF;
        }
        let wait = backoff_with_jitter(backoff);
        tracing::info!(retry_secs = wait.as_secs_f32(), "reconnecting to labd");
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = shutdown.cancelled() => break,
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }

    Ok(())
}

fn backoff_with_jitter(base: Duration) -> Duration {
    // Lightweight jitter (0..=25%) derived from current subsecond nanoseconds.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    let max_jitter_ms = (base.as_millis() as u64 / 4).max(1);
    let jitter_ms = nanos % max_jitter_ms;
    base + Duration::from_millis(jitter_ms)
}

fn build_ws_request(
    url: &str,
    token: &str,
    cf_token: Option<&(String, zeroize::Zeroizing<String>)>,
) -> anyhow::Result<tokio_tungstenite::tungstenite::http::Request<()>> {
    let mut req = url.into_client_request()?;
    let headers = req.headers_mut();
    headers.insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    headers.insert(
        "User-Agent",
        HeaderValue::from_static(concat!("lab-tart-node/", env!("CARGO_PKG_VERSION"))),
    );
    if let Some((cid, csec)) = cf_token {
        headers.insert("CF-Access-Client-Id", HeaderValue::from_str(cid)?);
        headers.insert("CF-Access-Client-Secret", HeaderValue::from_str(csec)?);
    }
    Ok(req)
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

fn adapt_tungstenite<S>(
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
            WsFrame::Binary(b) => TungMessage::Binary(b.into()),
            WsFrame::Ping(p) => TungMessage::Ping(p.into()),
            WsFrame::Pong(p) => TungMessage::Pong(p.into()),
            WsFrame::Close(_) => TungMessage::Close(None),
        }))
    });
    let mapped_stream = stream.filter_map(|item| {
        futures_util::future::ready(match item {
            Ok(TungMessage::Text(t)) => Some(Ok(WsFrame::Text(t.to_string()))),
            Ok(TungMessage::Binary(b)) => Some(Ok(WsFrame::Binary(b.to_vec()))),
            Ok(TungMessage::Ping(p)) => Some(Ok(WsFrame::Ping(p.to_vec()))),
            Ok(TungMessage::Pong(p)) => Some(Ok(WsFrame::Pong(p.to_vec()))),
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
