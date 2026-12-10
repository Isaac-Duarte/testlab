//! Remote compute node discovery (`GET /api/nodes`) and outbound Mac node WebSocket
//! session endpoint (`GET /api/node/ws`).
//!
//! Security boundary: `/api/node/ws` is mounted outside `require_user` and uses dedicated
//! machine-to-machine authentication (`Authorization: Bearer labnode_...`, constant-time
//! SHA-256 verification). It never resolves a human `User`, never accepts Cloudflare Access
//! JWTs or `lab_...` user API tokens, rejects any request carrying an `Origin` header (`403`),
//! and enforces the shared `auth_failures` rate limiter.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::Key;
use chacha20poly1305::aead::Generate as _;
use futures_util::{Sink, Stream};
use lab_core::{ApiError, NodeInfo};
use lab_tart::{NodeHub, WsFrame};
use subtle::ConstantTimeEq as _;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::auth::{CurrentUser, extract_bearer};
use crate::error::ApiJson;
use crate::ratelimit::client_ip_key;
use crate::state::AppState;

/// Prefix required on every remote node bearer token (distinct from user `lab_...` API tokens).
pub const NODE_TOKEN_PREFIX: &str = "labnode_";

/// Maximum WebSocket frame/message size accepted on `/api/node/ws` (16 MiB safety cap).
const NODE_WS_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Generate a fresh 256-bit remote node bearer token and its lowercase hex SHA-256 digest.
///
/// Format: `labnode_<8hex>_<32-byte-csprng-base64url>`.
#[must_use]
pub fn generate_node_token() -> (String, String) {
    let prefix_bytes = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
    let secret_bytes = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
    let prefix = format!("{NODE_TOKEN_PREFIX}{}", hex::encode(&prefix_bytes[..4]));
    let body = URL_SAFE_NO_PAD.encode(*secret_bytes);
    let secret = format!("{prefix}_{body}");
    let sha256 = crate::db::hash_token(&secret);
    (secret, sha256)
}

/// Constant-time verification of a `labnode_...` Bearer secret against a lowercase hex SHA-256 digest.
#[must_use]
pub fn verify_node_token(raw_bearer: &str, expected_sha256_hex: &str) -> bool {
    let secret = raw_bearer.trim();
    if !secret.starts_with(NODE_TOKEN_PREFIX) {
        return false;
    }
    let digest = crate::db::hash_token(secret);
    let expected = expected_sha256_hex.trim();
    if digest.len() != expected.len() {
        return false;
    }
    bool::from(digest.as_bytes().ct_eq(expected.as_bytes()))
}

/// Snapshot of configured remote compute nodes for `GET /api/nodes` and [`lab_core::HostCapacity::nodes`].
pub fn current_nodes(st: &AppState) -> Vec<NodeInfo> {
    let Some(hub) = st.tart_hub.as_ref() else {
        return Vec::new();
    };
    let mut info = hub.node_info();
    if let Some(cap) = info.capacity.as_mut() {
        cap.memory_reserved_mib = cap
            .memory_reserved_mib
            .max(st.config.tart.memory_reserve_mib);
    }
    vec![info]
}

/// Configured remote compute nodes (e.g. Apple Silicon Mac Tart nodes) with live online/offline
/// status and reported hardware capacity.
#[utoipa::path(
    get,
    path = "/api/nodes",
    tag = "host",
    responses((status = 200, body = Vec<NodeInfo>))
)]
pub async fn list_nodes(State(st): State<AppState>, _user: CurrentUser) -> ApiJson<Vec<NodeInfo>> {
    ApiJson(current_nodes(&st))
}

/// Best-effort peer address extractor that succeeds even in `tower::oneshot` tests without `ConnectInfo`.
pub struct OptionalPeer(pub Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for OptionalPeer {
    type Rejection = std::convert::Infallible;

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "FromRequestParts trait requires an async signature"
    )]
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0);
        Ok(Self(peer))
    }
}

/// Outbound WebSocket endpoint for the remote `lab-tart-node` daemon.
///
/// Mounted outside `require_user`; authenticates strictly with `Authorization: Bearer labnode_...`,
/// rejects any `Origin` header (`403`), enforces `auth_failures` rate limiting (`429`), and returns
/// `404` when `[tart]` is disabled.
pub async fn node_ws(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let (Some(hub), Some(expected_hash)) = (
        st.config
            .tart
            .enabled
            .then(|| st.tart_hub.clone())
            .flatten(),
        st.tart_token_sha256.as_deref(),
    ) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Remote Mac node support is not enabled on this host",
            Some("Enable [tart] in labd.toml to accept remote node connections."),
        );
    };

    // Only the Mac daemon connects here, never a browser -> reject any Origin header (CSWSH defense).
    if headers.contains_key(header::ORIGIN) {
        return json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Browser Origin headers are not allowed on /api/node/ws",
            Some("Connect using lab-tart-node without an Origin header."),
        );
    }

    let ip_key = client_ip_key(peer, &headers);
    if let Some(retry) = st.ratelimit.auth_failures.is_limited(&ip_key) {
        return rate_limited(retry);
    }

    let authed = extract_bearer(&headers).is_some_and(|tok| verify_node_token(tok, expected_hash));
    if !authed {
        let _ = st.ratelimit.auth_failures.check(&ip_key);
        return json_error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Invalid or missing remote node token",
            Some("Pass Authorization: Bearer labnode_... matching tart.token_sha256."),
        );
    }

    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                &rejection.body_text(),
                Some("Connect to /api/node/ws using a WebSocket upgrade request."),
            );
        }
    };

    let shutdown = st.shutdown.clone();
    ws.max_message_size(NODE_WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| serve_node_ws(socket, hub, shutdown))
}

async fn serve_node_ws(socket: WebSocket, hub: Arc<NodeHub>, shutdown: CancellationToken) {
    let node_id = hub.node_id().to_owned();
    tracing::info!(node_id = %node_id, "remote Tart node WebSocket connected");
    match hub.accept_session(AxumWsAdapter(socket), shutdown).await {
        Ok(()) => tracing::info!(node_id = %node_id, "remote Tart node WebSocket session ended"),
        Err(reason) => {
            tracing::warn!(node_id = %node_id, reason = %reason, "remote Tart node session closed");
        }
    }
}

/// Bridges Axum's [`WebSocket`] into `lab_tart`'s transport-agnostic [`WsFrame`] stream/sink.
struct AxumWsAdapter(WebSocket);

impl Stream for AxumWsAdapter {
    type Item = Result<WsFrame, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.0).poll_next(cx) {
            Poll::Ready(Some(Ok(msg))) => Poll::Ready(Some(Ok(from_axum_msg(msg)))),
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Sink<WsFrame> for AxumWsAdapter {
    type Error = axum::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_ready(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, item: WsFrame) -> Result<(), Self::Error> {
        Pin::new(&mut self.0).start_send(to_axum_msg(item))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_close(cx)
    }
}

fn from_axum_msg(msg: Message) -> WsFrame {
    match msg {
        Message::Text(t) => WsFrame::Text(t.to_string()),
        Message::Binary(b) => WsFrame::Binary(b.to_vec()),
        Message::Ping(p) => WsFrame::Ping(p.to_vec()),
        Message::Pong(p) => WsFrame::Pong(p.to_vec()),
        Message::Close(c) => WsFrame::Close(c.map(|f| f.reason.to_string())),
    }
}

fn to_axum_msg(frame: WsFrame) -> Message {
    match frame {
        WsFrame::Text(t) => Message::Text(t.into()),
        WsFrame::Binary(b) => Message::Binary(b.into()),
        WsFrame::Ping(p) => Message::Ping(p.into()),
        WsFrame::Pong(p) => Message::Pong(p.into()),
        WsFrame::Close(reason) => Message::Close(reason.map(|r| CloseFrame {
            code: 1000,
            reason: r.into(),
        })),
    }
}

fn json_error(status: StatusCode, code: &str, message: &str, hint: Option<&str>) -> Response {
    (
        status,
        axum::Json(ApiError {
            code: code.into(),
            message: message.into(),
            hint: hint.map(str::to_owned),
            field: None,
        }),
    )
        .into_response()
}

fn rate_limited(retry_after_secs: u64) -> Response {
    let mut resp = json_error(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
        "Too many failed authentication attempts",
        Some(&format!("Try again in {retry_after_secs} seconds.")),
    );
    if let Ok(v) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_node_token_format_and_verification() {
        let (secret, sha) = generate_node_token();
        assert!(secret.starts_with("labnode_"), "{secret}");
        let rest = secret.strip_prefix("labnode_").unwrap();
        let (hex_prefix, body) = rest.split_once('_').unwrap();
        assert_eq!(hex_prefix.len(), 8);
        assert!(hex_prefix.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!body.is_empty());
        assert_eq!(sha.len(), 64);
        assert!(sha.chars().all(|c| c.is_ascii_hexdigit()));

        assert!(verify_node_token(&secret, &sha));
        assert!(!verify_node_token("lab_12345678_secret", &sha));
        assert!(!verify_node_token("labnode_wrong_secret", &sha));
        assert!(!verify_node_token(&secret, "short"));
    }
}
