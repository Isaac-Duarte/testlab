//! Scoped worker artifact download routes (`/api/node/artifacts/*`) and unified 64 MiB resumable
//! multipart/chunked upload routes for worker nodes (`/api/node/artifacts/uploads/*`), admin ISOs
//! (`/api/images/uploads/*`), and software pack artifacts (`/api/packs/uploads/*`) (§6.1–6.4, §8.2,
//! §9.3, §9.7).

mod download;
mod engine;
mod iso;
mod node;
mod pack;

use std::net::SocketAddr;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use lab_core::ApiError;
use serde::Deserialize;
use utoipa::IntoParams;

use crate::api::nodes::authenticate_node;
use crate::auth::extract_bearer;
use crate::ratelimit::resolve_client_ip;
use crate::state::AppState;

pub use download::{node_download_artifact, node_download_pack_artifact};
pub use iso::*;
pub use node::{
    node_complete_upload, node_head_upload, node_patch_upload_chunk, node_sign_upload_parts,
    node_start_upload,
};
pub use pack::*;

/// Maximum `PATCH` chunk body size (64 MiB + small headroom; fixed uniform part size per §6.4).
pub const MAX_CHUNK_BODY_BYTES: usize = (lab_node::DEFAULT_ARTIFACT_CHUNK_BYTES as usize) + 1024;

/// Query string for `PATCH .../uploads/{id}?offset=<bytes>`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ChunkOffsetQuery {
    /// Byte offset where this chunk starts (must match the session's current `written_bytes`).
    #[serde(default)]
    pub offset: u64,
}

pub(super) fn json_error(
    status: StatusCode,
    code: &str,
    message: &str,
    hint: Option<&str>,
) -> Response {
    (
        status,
        axum::Json(ApiError {
            code: code.to_owned(),
            message: message.to_owned(),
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
        "Too many failed node authentication attempts",
        Some(&format!("Try again in {retry_after_secs} seconds.")),
    );
    if let Ok(v) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// Authenticate a machine-to-machine worker node request on `/api/node/artifacts/*`:
/// rejects `Origin` (`403`), enforces `auth_failures` IP rate limiting (`429`), and verifies
/// `Authorization: Bearer labnode_...` in constant time against PostgreSQL `nodes`.
pub(super) async fn require_node_auth(
    st: &AppState,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> Result<std::sync::Arc<crate::providers::NodeHandle>, Response> {
    if headers.contains_key(header::ORIGIN) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Browser Origin headers are not allowed on /api/node/artifacts/*",
            Some("Connect using lab-node without an Origin header."),
        ));
    }

    let ip_key = resolve_client_ip(
        peer,
        headers,
        &st.trusted_proxies,
        st.config.auth.cloudflare_access.is_some(),
    );
    if let Some(retry) = st.ratelimit.auth_failures.is_limited(&ip_key) {
        return Err(rate_limited(retry));
    }

    let authed = match extract_bearer(headers) {
        Some(tok) => authenticate_node(st, tok).await,
        None => None,
    };
    let Some(handle) = authed else {
        let _ = st.ratelimit.auth_failures.check(&ip_key);
        return Err(json_error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Invalid or missing node bearer token",
            Some("Authenticate with a valid labnode_... token."),
        ));
    };
    Ok(handle)
}
