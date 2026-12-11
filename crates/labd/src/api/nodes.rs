//! Remote compute node discovery (`GET /api/nodes`) and outbound worker node WebSocket
//! session endpoint (`GET /api/node/ws`).
//!
//! Security boundary: `/api/node/ws` is mounted outside `require_user` and uses dedicated
//! machine-to-machine authentication (`Authorization: Bearer labnode_...`, constant-time
//! SHA-256 verification). It never resolves a human `User`, never accepts Cloudflare Access
//! JWTs or `lab_...` user API tokens, rejects any request carrying an `Origin` header (`403`),
//! and enforces the shared `auth_failures` rate limiter.
//!
//! Supports both Protocol v2 (`lab_node::NodeSession`) nodes enrolled in PostgreSQL `nodes`
//! and legacy Tart v1 (`lab_tart::NodeHub`) nodes configured via `[tart]`.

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
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use crate::auth::{CurrentUser, extract_bearer};
use crate::db;
use crate::error::ApiJson;
use crate::providers::{NodeHandle, NodeTransport};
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
    st.nodes.remote_node_infos()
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

/// Authenticate a `labnode_...` bearer token against registered remote nodes (in-memory registry
/// and PostgreSQL `nodes` table).
async fn authenticate_node(st: &AppState, raw_token: &str) -> Option<Arc<NodeHandle>> {
    let token = raw_token.trim();
    if !token.starts_with(NODE_TOKEN_PREFIX) {
        return None;
    }

    // 1. Check DB `nodes` table by O(1) `token_prefix` for enrolled Protocol v2 nodes.
    if let Some(prefix) = db::extract_token_prefix(token, NODE_TOKEN_PREFIX)
        && let Ok(Some(rec)) = db::find_node_by_token_prefix(&st.db, &prefix).await
        && verify_node_token(token, &rec.token_hash)
    {
        if let Some(existing) = st.nodes.get(&rec.id) {
            return Some(existing);
        }
        // Newly enrolled node not yet in NodeRegistry: hydrate a Protocol v2 NodeSession on the fly.
        let instance_id = db::instance_id(&st.db).await.ok()?;
        let session_cfg = lab_node::NodeSessionConfig::new(&rec.id, &rec.name, &instance_id)
            .with_expected_provider(rec.provider)
            .with_max_vms(rec.max_vms)
            .with_memory_reserve_mib(rec.memory_reserve_mib);
        let session = Arc::new(lab_node::NodeSession::new(session_cfg));
        let handle = Arc::new(NodeHandle::remote_v2(
            &rec,
            session,
            st.config.stop_timeout_secs,
        ));
        st.nodes.register(handle.clone());
        return Some(handle);
    }

    // 2. Check registered remote handles (covers legacy `[tart]` nodes whose token_sha256 has no
    //    `labnode_<8hex>` prefix stored in `labd.toml`).
    for handle in st.nodes.list() {
        if !handle.is_remote() {
            continue;
        }
        if let Some(expected_hash) = handle.token_sha256.as_deref()
            && verify_node_token(token, expected_hash)
        {
            return Some(handle);
        }
    }

    None
}

/// Outbound WebSocket endpoint for remote worker nodes (`lab-node` Protocol v2 and legacy
/// `lab-tart-node` v1).
///
/// Mounted outside `require_user`; authenticates strictly with `Authorization: Bearer labnode_...`,
/// rejects any `Origin` header (`403`), enforces `auth_failures` rate limiting (`429`), and returns
/// `404` when no remote node is configured or enrolled.
pub async fn node_ws(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let has_db_remote_nodes = db::list_nodes(&st.db)
        .await
        .is_ok_and(|rows| rows.iter().any(|r| r.id != db::LOCAL_NODE_ID));
    if !st.nodes.has_remote_nodes() && !has_db_remote_nodes {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "No remote compute nodes are configured or enrolled on this controller",
            Some("Enroll a worker node or enable [tart] in labd.toml to accept node connections."),
        );
    }

    // Only worker daemons connect here, never a browser -> reject any Origin header (CSWSH defense).
    if headers.contains_key(header::ORIGIN) {
        return json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Browser Origin headers are not allowed on /api/node/ws",
            Some("Connect using lab-node or lab-tart-node without an Origin header."),
        );
    }

    let ip_key = client_ip_key(peer, &headers);
    if let Some(retry) = st.ratelimit.auth_failures.is_limited(&ip_key) {
        return rate_limited(retry);
    }

    let authed_handle = match extract_bearer(&headers) {
        Some(tok) => authenticate_node(&st, tok).await,
        None => None,
    };
    let Some(handle) = authed_handle else {
        let _ = st.ratelimit.auth_failures.check(&ip_key);
        return json_error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Invalid or missing remote node token",
            Some("Pass Authorization: Bearer labnode_... matching a registered compute node."),
        );
    };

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

    ws.max_message_size(NODE_WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| serve_node_ws(socket, st, handle))
}

async fn serve_node_ws(socket: WebSocket, st: AppState, handle: Arc<NodeHandle>) {
    let node_id = handle.id.clone();
    let shutdown = st.shutdown.clone();

    // Schedule immediate post-connect sync (reconciler poke + orphan tl-golden-* build VM reap).
    let st_sync = st.clone();
    let handle_sync = handle.clone();
    let sync_task = st.tracker.spawn(async move {
        // Wait briefly for Hello/Welcome handshake to mark the handle online.
        for _ in 0..100 {
            if handle_sync.is_online() {
                on_node_connected(&st_sync, &handle_sync).await;
                return;
            }
            if st_sync.shutdown.is_cancelled() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });

    match &handle.transport {
        NodeTransport::RemoteV2 { session, .. } => {
            tracing::info!(node_id = %node_id, "remote Protocol v2 node WebSocket connected");
            match session
                .accept_session(AxumV2WsAdapter(socket), shutdown)
                .await
            {
                Ok(()) => tracing::info!(node_id = %node_id, "remote node WebSocket session ended"),
                Err(reason) => {
                    tracing::warn!(node_id = %node_id, reason = %reason, "remote node session closed");
                }
            }
        }
        NodeTransport::RemoteTartV1 { hub, .. } => {
            tracing::info!(node_id = %node_id, "remote Tart node WebSocket connected");
            match hub
                .accept_session(AxumTartWsAdapter(socket), shutdown)
                .await
            {
                Ok(()) => {
                    tracing::info!(node_id = %node_id, "remote Tart node WebSocket session ended");
                }
                Err(reason) => {
                    tracing::warn!(node_id = %node_id, reason = %reason, "remote Tart node session closed");
                }
            }
        }
        NodeTransport::Local { .. } => {
            tracing::warn!(node_id = %node_id, "rejected WebSocket session for local-only node");
        }
    }

    sync_task.abort();
    let _ = db::touch_node_last_seen(&st.db, &node_id, db::now()).await;
}

/// Immediate post-handshake controller actions on node connect/reconnect (§3.1, §3.2):
/// 1. Persist runtime metadata & `last_seen_at` to `nodes`.
/// 2. Trigger an immediate reconciler pass (`st.reconcile.notify_one()`).
/// 3. Reap any orphaned `tl-golden-*` build VMs belonging to dead/non-running build jobs.
pub async fn on_node_connected(st: &AppState, handle: &Arc<NodeHandle>) {
    let now = db::now();
    match &handle.transport {
        NodeTransport::RemoteV2 { session, .. } => {
            let snap = session.snapshot();
            let _ = db::update_node_runtime(
                &st.db,
                &handle.id,
                Some(&snap.node_name),
                snap.arch.as_deref().unwrap_or(""),
                snap.version.as_deref(),
                &snap.capabilities,
                now,
            )
            .await;
        }
        NodeTransport::RemoteTartV1 { hub, .. } => {
            let info = hub.node_info();
            let _ = db::update_node_runtime(
                &st.db,
                &handle.id,
                Some(&info.name),
                "",
                info.version.as_deref(),
                &handle.capabilities(),
                now,
            )
            .await;
        }
        NodeTransport::Local { .. } => {}
    }

    // Reap orphaned `tl-golden-*` build VMs on node reconnect (§3.2).
    let reaped = reap_orphaned_build_vms_on_node(st, handle).await;
    for vm in reaped {
        tracing::warn!(node_id = %handle.id, vm, "reaped orphaned golden build VM on node reconnect");
    }

    st.reconcile.notify_one();
}

/// Reap any stopped or running `tl-golden-*` build VMs on `handle` that do not belong to an
/// actively running build job in `st.jobs` (§3.2).
pub async fn reap_orphaned_build_vms_on_node(
    st: &AppState,
    handle: &Arc<NodeHandle>,
) -> Vec<String> {
    let Ok(provider) = handle.require_online_provider() else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    let prefix = st
        .images
        .library()
        .map_or(crate::images::golden::GOLDEN_PREFIX, |l| {
            l.build_prefix.as_str()
        });

    // 1. Check explicitly tracked `active_build_vms` rows for this node.
    if let Ok(tracked) = db::list_active_build_vms(&st.db, &handle.id).await {
        for (vm_name, job_id) in tracked {
            let still_active = job_id.is_some_and(|jid| st.jobs.is_job_active(jid));
            if still_active {
                continue;
            }
            match provider.delete(&vm_name).await {
                Ok(()) | Err(lab_core::LabError::NotFound { .. }) => {
                    let _ = db::clear_active_build_vm(&st.db, &handle.id, &vm_name).await;
                    let _ = tokio::fs::remove_file(
                        st.config
                            .data_dir
                            .join("images/build")
                            .join(format!("{vm_name}.iso")),
                    )
                    .await;
                    removed.push(vm_name);
                }
                Err(e) => {
                    tracing::warn!(node_id = %handle.id, vm = %vm_name, error = %e, "couldn't delete orphaned tracked build VM on reconnect");
                }
            }
        }
    }

    // 2. Also scan live hypervisor domains matching `tl-golden-*` when no build activity is in flight
    //    (covers crashes before `active_build_vms` could be recorded).
    let any_build_active = st.jobs.has_active_build_job();
    if !any_build_active && let Ok(domains) = provider.list().await {
        for d in domains {
            if d.backend_ref.starts_with(prefix) && !removed.contains(&d.backend_ref) {
                if let Err(e) = provider.delete(&d.backend_ref).await {
                    tracing::warn!(node_id = %handle.id, vm = %d.backend_ref, error = %e, "couldn't delete orphaned golden build VM on reconnect");
                } else {
                    let _ = db::clear_active_build_vm(&st.db, &handle.id, &d.backend_ref).await;
                    removed.push(d.backend_ref);
                }
            }
        }
    }

    removed
}

/// Bridges Axum's [`WebSocket`] into `lab_node`'s zero-copy [`lab_node::WsFrame`] stream/sink.
struct AxumV2WsAdapter(WebSocket);

impl Stream for AxumV2WsAdapter {
    type Item = Result<lab_node::WsFrame, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.0).poll_next(cx) {
            Poll::Ready(Some(Ok(msg))) => Poll::Ready(Some(Ok(from_axum_v2_msg(msg)))),
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Sink<lab_node::WsFrame> for AxumV2WsAdapter {
    type Error = axum::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_ready(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, item: lab_node::WsFrame) -> Result<(), Self::Error> {
        Pin::new(&mut self.0).start_send(to_axum_v2_msg(item))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_close(cx)
    }
}

fn from_axum_v2_msg(msg: Message) -> lab_node::WsFrame {
    match msg {
        Message::Text(t) => lab_node::WsFrame::Text(t.to_string()),
        Message::Binary(b) => lab_node::WsFrame::Binary(b),
        Message::Ping(p) => lab_node::WsFrame::Ping(p),
        Message::Pong(p) => lab_node::WsFrame::Pong(p),
        Message::Close(c) => lab_node::WsFrame::Close(c.map(|f| f.reason.to_string())),
    }
}

fn to_axum_v2_msg(frame: lab_node::WsFrame) -> Message {
    match frame {
        lab_node::WsFrame::Text(t) => Message::Text(t.into()),
        lab_node::WsFrame::Binary(b) => Message::Binary(b),
        lab_node::WsFrame::Ping(p) => Message::Ping(p),
        lab_node::WsFrame::Pong(p) => Message::Pong(p),
        lab_node::WsFrame::Close(reason) => Message::Close(reason.map(|r| CloseFrame {
            code: 1000,
            reason: r.into(),
        })),
    }
}

/// Bridges Axum's [`WebSocket`] into legacy `lab_tart`'s [`lab_tart::WsFrame`] stream/sink.
struct AxumTartWsAdapter(WebSocket);

impl Stream for AxumTartWsAdapter {
    type Item = Result<lab_tart::WsFrame, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.0).poll_next(cx) {
            Poll::Ready(Some(Ok(msg))) => Poll::Ready(Some(Ok(from_axum_tart_msg(msg)))),
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Sink<lab_tart::WsFrame> for AxumTartWsAdapter {
    type Error = axum::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_ready(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, item: lab_tart::WsFrame) -> Result<(), Self::Error> {
        Pin::new(&mut self.0).start_send(to_axum_tart_msg(item))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_close(cx)
    }
}

fn from_axum_tart_msg(msg: Message) -> lab_tart::WsFrame {
    match msg {
        Message::Text(t) => lab_tart::WsFrame::Text(t.to_string()),
        Message::Binary(b) => lab_tart::WsFrame::Binary(b.to_vec()),
        Message::Ping(p) => lab_tart::WsFrame::Ping(p.to_vec()),
        Message::Pong(p) => lab_tart::WsFrame::Pong(p.to_vec()),
        Message::Close(c) => lab_tart::WsFrame::Close(c.map(|f| f.reason.to_string())),
    }
}

fn to_axum_tart_msg(frame: lab_tart::WsFrame) -> Message {
    match frame {
        lab_tart::WsFrame::Text(t) => Message::Text(t.into()),
        lab_tart::WsFrame::Binary(b) => Message::Binary(b.into()),
        lab_tart::WsFrame::Ping(p) => Message::Ping(p.into()),
        lab_tart::WsFrame::Pong(p) => Message::Pong(p.into()),
        lab_tart::WsFrame::Close(reason) => Message::Close(reason.map(|r| CloseFrame {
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
