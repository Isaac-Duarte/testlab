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

use axum::http::HeaderMap;
use axum::response::Response;
use serde::Deserialize;
use utoipa::IntoParams;

use crate::api::nodes::{NodeAuthSurface, require_node_request_auth};
pub(super) use crate::error::json_error;
use crate::state::AppState;

pub use download::*;
pub use iso::*;
pub use node::*;
pub use pack::*;

/// Maximum `PATCH` chunk body size (64 MiB + small headroom; fixed uniform part size per §6.4).
pub const MAX_CHUNK_BODY_BYTES: usize =
    (lab_node_proto::DEFAULT_ARTIFACT_CHUNK_BYTES as usize) + 1024;

/// Query string for `PATCH .../uploads/{id}?offset=<bytes>`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ChunkOffsetQuery {
    /// Byte offset where this chunk starts (must match the session's current `written_bytes`).
    #[serde(default)]
    pub offset: u64,
}

/// Authenticate a machine-to-machine worker node request on `/api/node/artifacts/*`:
/// rejects `Origin` (`403`), enforces dedicated `node_auth_failures` IP rate limiting (`429`),
/// and verifies `Authorization: Bearer labnode_...` in constant time against PostgreSQL `nodes`.
pub(super) async fn require_node_auth(
    st: &AppState,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> Result<std::sync::Arc<crate::providers::NodeHandle>, Response> {
    require_node_request_auth(st, peer, headers, NodeAuthSurface::Artifacts).await
}
