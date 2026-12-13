//! Compute node management (`/api/nodes*`), one-time enrollment (`POST /api/node/join`),
//! and outbound Protocol v2 worker WebSocket sessions (`GET /api/node/ws`).
//!
//! Security boundary (§8.1): `/api/node/join` and `/api/node/ws` are mounted outside
//! `require_user` and use dedicated machine-to-machine credentials (`labjoin_...` / `labnode_...`,
//! constant-time SHA-256 verification). They never resolve a human `User`, never accept
//! Cloudflare Access JWTs or `lab_...` user API tokens, reject any request carrying an `Origin`
//! header (`403`), and enforce dedicated IP rate limiting.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::Key;
use chacha20poly1305::aead::Generate as _;
use futures_util::{Sink, Stream};
use lab_core::{
    ApiError, CreateJoinTokenRequest, CreateJoinTokenResponse, DeleteNodeQuery, DrainNodeVmsAction,
    DrainNodeVmsRequest, DrainNodeVmsResponse, ImageKind, ImageState, LabError, LabResult,
    MAX_MACOS_CONCURRENT_VMS, MachineState, NodeInfo, NodeJoinRequest, NodeJoinResponse,
    NodeJoinTokenInfo, ProviderKind, StopRequest, UpdateNodeRequest, WarmCacheRequest,
    WarmCacheResponse,
};
use subtle::ConstantTimeEq as _;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::auth::{CurrentUser, extract_bearer};
use crate::db::{self, JoinEnrollParams, NodeJoinTokenRecord};
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult, json_error, rate_limited_response};
use crate::providers::{NodeHandle, NodeTransport};
use crate::ratelimit::{is_trusted_proxy, resolve_client_ip};
use crate::state::AppState;

/// Prefix required on every remote node bearer token (distinct from user `lab_...` API tokens).
pub const NODE_TOKEN_PREFIX: &str = "labnode_";

/// Embedded `deploy/install-node.sh` worker installer script served by `GET /api/node/install-node.sh`
/// so operators can bootstrap fresh worker hosts without cloning the Testlab repository.
pub const INSTALL_NODE_SCRIPT: &str = include_str!("../../../../deploy/install-node.sh");

/// Maximum WebSocket frame/message size accepted on `/api/node/ws` (16 MiB safety cap).
const NODE_WS_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Default join token lifetime in minutes (15m, §7.3).
const DEFAULT_JOIN_TOKEN_TTL_MINUTES: u32 = 15;
/// Maximum join token lifetime in minutes (24 hours).
const MAX_JOIN_TOKEN_TTL_MINUTES: u32 = 24 * 60;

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

/// Snapshot of all registered compute nodes for `GET /api/nodes` and [`lab_core::HostCapacity::nodes`].
pub fn current_nodes(st: &AppState) -> Vec<NodeInfo> {
    st.nodes.all_node_infos()
}

fn join_token_to_api(
    rec: NodeJoinTokenRecord,
    created_by_login: Option<String>,
) -> NodeJoinTokenInfo {
    NodeJoinTokenInfo {
        id: rec.id,
        token_prefix: rec.token_prefix,
        suggested_name: rec.suggested_name,
        expected_provider: rec.expected_provider,
        created_by: rec.created_by,
        created_by_login,
        created_at: rec.created_at,
        expires_at: rec.expires_at,
        used_at: rec.used_at,
        used_by_node_id: rec.used_by_node_id,
    }
}

/// Hydrate or retrieve a Protocol v2 [`NodeHandle`] in `st.nodes` for a PostgreSQL `nodes` row.
async fn hydrate_remote_node(
    st: &AppState,
    rec: &db::NodeRecord,
) -> Result<Arc<NodeHandle>, LabError> {
    if let Some(existing) = st.nodes.get(&rec.id) {
        existing.apply_record(rec);
        return Ok(existing);
    }
    let instance_id = db::instance_id(&st.db).await?;
    let mut session_cfg = lab_node::NodeSessionConfig::new(&rec.id, &rec.name, &instance_id)
        .with_expected_provider(rec.provider)
        .with_max_vms(rec.max_vms)
        .with_memory_reserve_mib(rec.memory_reserve_mib)
        .with_artifact_storage_origin(st.artifacts.storage_origin())
        .with_handshake_policy(crate::providers::default_handshake_policy());
    session_cfg.artifact_chunk_bytes = st.config.artifacts.part_size_bytes();
    let session = Arc::new(lab_node::NodeSession::new(session_cfg));
    let handle = Arc::new(NodeHandle::remote_v2(
        rec,
        session,
        st.config.stop_timeout_secs,
    ));
    st.nodes.register(handle.clone());
    Ok(handle)
}

// ---------- Protected `/api/nodes*` CRUD endpoints ----------

/// List all enrolled compute nodes with live online/offline status, capabilities, version skew,
/// draining state, and reported hardware capacity (`lab:read` allowed).
#[utoipa::path(
    get,
    path = "/api/nodes",
    tag = "host",
    responses((status = 200, body = Vec<NodeInfo>))
)]
pub async fn list_nodes(State(st): State<AppState>, _user: CurrentUser) -> ApiJson<Vec<NodeInfo>> {
    ApiJson(current_nodes(&st))
}

/// Inspect one compute node by id (`lab:read` allowed).
#[utoipa::path(
    get,
    path = "/api/nodes/{id}",
    tag = "host",
    params(("id" = String, Path, description = "Compute node id")),
    responses(
        (status = 200, body = NodeInfo),
        (status = 404, body = ApiError, description = "Node not found"),
    )
)]
pub async fn get_node(
    State(st): State<AppState>,
    _user: CurrentUser,
    ApiPath(id): ApiPath<String>,
) -> AppResult<ApiJson<NodeInfo>> {
    let handle = st
        .nodes
        .get(&id)
        .ok_or_else(|| LabError::not_found(format!("Compute node '{id}'")))?;
    Ok(ApiJson(handle.node_info()))
}

/// Admin human-only: update a compute node's display name, draining/schedulable flags, RAM
/// reserve, concurrent VM limit, or placement labels.
#[utoipa::path(
    patch,
    path = "/api/nodes/{id}",
    tag = "host",
    params(("id" = String, Path, description = "Compute node id")),
    request_body = UpdateNodeRequest,
    responses(
        (status = 200, body = NodeInfo),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
    )
)]
pub async fn update_node(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<UpdateNodeRequest>,
) -> AppResult<ApiJson<NodeInfo>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let existing = db::get_node(&st.db, &id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Compute node '{id}'")))?;

    let name = match req.name.as_deref() {
        Some(raw) => {
            let t = raw.trim();
            if t.is_empty() || t.len() > 64 {
                return Err(LabError::invalid(
                    "Node name must be 1 to 64 characters",
                    Some("Provide a short human-readable node name."),
                )
                .on_field("name")
                .into());
            }
            Some(t)
        }
        None => None,
    };

    let max_vms_update = match req.max_vms {
        None => None,
        Some(0) => Some(None),
        Some(limit) => {
            if existing.provider == ProviderKind::Tart && limit > MAX_MACOS_CONCURRENT_VMS {
                return Err(LabError::invalid(
                    format!(
                        "macOS Tart nodes allow at most {MAX_MACOS_CONCURRENT_VMS} concurrent VMs (got {limit})"
                    ),
                    Some("Set max_vms to 1 or 2."),
                )
                .on_field("max_vms")
                .into());
            }
            Some(Some(limit))
        }
    };

    let labels: Option<Vec<String>> = match req.labels.as_ref() {
        Some(list) => {
            if list.len() > 32 {
                return Err(LabError::invalid("At most 32 labels per node", None)
                    .on_field("labels")
                    .into());
            }
            let mut cleaned = Vec::with_capacity(list.len());
            for item in list {
                let t = item.trim();
                if t.is_empty()
                    || t.len() > 48
                    || !t
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._-:=/".contains(c))
                {
                    return Err(LabError::invalid(
                        format!("Label \"{t}\" is not valid"),
                        Some("Use 1-48 ASCII letters, digits, or ._-:=/ characters."),
                    )
                    .on_field("labels")
                    .into());
                }
                if !cleaned.iter().any(|x| x == t) {
                    cleaned.push(t.to_owned());
                }
            }
            Some(cleaned)
        }
        None => None,
    };

    let update_hold_reason: Option<Option<&str>> = match req.update_hold_reason.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Some(None)
            } else if trimmed.chars().count() > 140 {
                return Err(LabError::invalid(
                    "Update hold reason must be 140 characters or fewer",
                    Some("Provide a short note explaining why this node is pinned."),
                )
                .on_field("update_hold_reason")
                .into());
            } else {
                Some(Some(trimmed))
            }
        }
    };

    let updated = db::update_node_settings(
        &st.db,
        &id,
        name,
        req.draining,
        req.schedulable,
        req.memory_reserve_mib,
        max_vms_update,
        labels.as_deref(),
        req.update_policy,
        update_hold_reason,
    )
    .await?
    .ok_or_else(|| LabError::not_found(format!("Compute node '{id}'")))?;

    let info = if let Some(handle) = st.nodes.get(&id) {
        handle.apply_record(&updated);
        handle.node_info()
    } else {
        hydrate_remote_node(&st, &updated).await?.node_info()
    };

    st.events.send(crate::events::Event::Node(info.clone()));
    if req.update_policy.is_some() {
        st.node_updates.notify_policy_changed();
    }

    db::audit(
        &st.db,
        Some(&user.0),
        "node.update",
        "node",
        Some(id),
        user.audit_detail(serde_json::to_value(&req).unwrap_or_default()),
    )
    .await?;

    Ok(ApiJson(info))
}

/// Admin human-only: remove a compute node from the cluster (refuses while VMs are still assigned
/// to it unless `?force=true` is passed).
#[utoipa::path(
    delete,
    path = "/api/nodes/{id}",
    tag = "host",
    params(
        ("id" = String, Path, description = "Compute node id"),
        DeleteNodeQuery,
    ),
    responses(
        (status = 204, description = "Node removed"),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
        (status = 409, body = ApiError, description = "Node still has machines assigned"),
    )
)]
pub async fn delete_node(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<DeleteNodeQuery>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let existing = db::get_node(&st.db, &id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Compute node '{id}'")))?;

    if !q.force {
        let count = db::count_machines_on_node(&st.db, &id).await?;
        if count > 0 {
            return Err(LabError::conflict(
                format!(
                    "Node '{}' still has {count} machine(s) assigned to it",
                    existing.name
                ),
                Some("Delete or archive those machines first, or pass ?force=true to remove the node anyway."),
            )
            .into());
        }
    }

    if let Some(handle) = st.nodes.get(&id) {
        handle.disconnect("Node removed by administrator");
    }
    let deleted = db::delete_node_with_force(&st.db, &id, q.force).await?;
    if !deleted {
        return Err(LabError::not_found(format!("Compute node '{id}'")).into());
    }
    st.nodes.remove(&id);

    db::audit(
        &st.db,
        Some(&user.0),
        "node.delete",
        "node",
        Some(id),
        serde_json::json!({ "name": existing.name, "force": q.force }),
    )
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Admin human-only: immediately disconnect a node's active WebSocket session and invalidate its
/// persistent `labnode_...` credential (zero restart).
#[utoipa::path(
    post,
    path = "/api/nodes/{id}/revoke",
    tag = "host",
    params(("id" = String, Path, description = "Compute node id")),
    responses(
        (status = 200, body = NodeInfo),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
    )
)]
pub async fn revoke_node(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<String>,
) -> AppResult<ApiJson<NodeInfo>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let existing = db::get_node(&st.db, &id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Compute node '{id}'")))?;

    // Replace token_prefix and token_hash with a non-`labnode_` revoked sentinel so the old
    // credential can never authenticate again.
    let revoked_prefix = format!("revoked_{}", Uuid::new_v4().simple());
    let revoked_hash = "0".repeat(64);
    db::replace_node_token(&st.db, &id, &revoked_prefix, &revoked_hash).await?;

    let info = if let Some(handle) = st.nodes.get(&id) {
        handle.disconnect("Node credential revoked by administrator");
        handle.node_info()
    } else {
        hydrate_remote_node(&st, &existing).await?.node_info()
    };

    db::audit(
        &st.db,
        Some(&user.0),
        "node.revoke",
        "node",
        Some(id),
        serde_json::json!({ "name": existing.name }),
    )
    .await?;

    Ok(ApiJson(info))
}

/// Admin human-only convenience action (§5.2): stop or hibernate all running VMs on a node
/// (typically after setting `draining = true` before host maintenance).
#[utoipa::path(
    post,
    path = "/api/nodes/{id}/drain-vms",
    tag = "host",
    params(("id" = String, Path, description = "Compute node id")),
    request_body = DrainNodeVmsRequest,
    responses(
        (status = 202, body = DrainNodeVmsResponse),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
        (status = 503, body = ApiError, description = "Node is offline"),
    )
)]
pub async fn drain_node_vms(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<DrainNodeVmsRequest>,
) -> AppResult<(StatusCode, ApiJson<DrainNodeVmsResponse>)> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let handle = st
        .nodes
        .get(&id)
        .ok_or_else(|| LabError::not_found(format!("Compute node '{id}'")))?;
    let _ = handle.require_online_provider()?;

    let machines = db::list_machines_on_node(&st.db, &id).await?;
    let mut jobs = Vec::new();
    let mut skipped_machine_ids = Vec::new();

    for m in machines {
        if m.imported || m.state != MachineState::Running {
            continue;
        }
        let res = match req.action {
            DrainNodeVmsAction::Stop => {
                crate::services::machines::stop_machine(
                    &st,
                    &user,
                    m.id,
                    StopRequest { force: req.force },
                )
                .await
            }
            DrainNodeVmsAction::Hibernate => {
                crate::services::machines::hibernate_machine(&st, &user, m.id).await
            }
        };
        match res {
            Ok(job) => jobs.push(job),
            Err(e) => {
                tracing::warn!(
                    node_id = %id,
                    machine = %m.name,
                    error = %e,
                    "skipping machine during node drain-vms"
                );
                skipped_machine_ids.push(m.id);
            }
        }
    }

    db::audit(
        &st.db,
        Some(&user.0),
        "node.drain_vms",
        "node",
        Some(id.clone()),
        serde_json::json!({
            "action": req.action,
            "force": req.force,
            "jobs": jobs.len(),
            "skipped": skipped_machine_ids.len(),
        }),
    )
    .await?;

    Ok((
        StatusCode::ACCEPTED,
        ApiJson(DrainNodeVmsResponse {
            node_id: id,
            action: req.action,
            jobs,
            skipped_machine_ids,
        }),
    ))
}

/// Admin human-only: pre-warm a ready golden image into a worker node's local cache via
/// `NodeRpcOp::EnsureImage` (§6.2).
#[utoipa::path(
    post,
    path = "/api/nodes/{id}/cache/warm",
    tag = "host",
    params(("id" = String, Path, description = "Compute node id")),
    request_body = WarmCacheRequest,
    responses(
        (status = 200, body = WarmCacheResponse),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
        (status = 503, body = ApiError),
    )
)]
pub async fn warm_node_cache(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<WarmCacheRequest>,
) -> AppResult<ApiJson<WarmCacheResponse>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let handle = st
        .nodes
        .get(&id)
        .ok_or_else(|| LabError::not_found(format!("Compute node '{id}'")))?;
    let _ = handle.require_online_provider()?;

    let rec = crate::images::store::get_image(&st.db, req.image_id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Image {}", req.image_id)))?;
    if rec.image.state != ImageState::Ready {
        return Err(LabError::conflict(
            format!("Image '{}' is not ready yet", rec.image.name),
            Some("Wait for the image download or build to complete before warming node caches."),
        )
        .into());
    }

    let image_ref = if handle.kind == ProviderKind::Tart {
        let oci = crate::catalog::Catalog::embedded()
            .os_entry(&rec.image.catalog_id)
            .and_then(|e| e.source.oci.clone())
            .ok_or_else(|| {
                LabError::invalid(
                    format!(
                        "Image '{}' does not map to a macOS Tart OCI image",
                        rec.image.name
                    ),
                    Some("Select a macOS catalog image when warming a Tart node cache."),
                )
            })?;
        lab_node_proto::ImageRef::Oci { reference: oci }
    } else {
        let sha256 = rec
            .image
            .sha256
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                LabError::invalid(
                    format!("Image '{}' has no recorded SHA-256 digest", rec.image.name),
                    Some("Rebuild or re-download the image so its SHA-256 digest is recorded."),
                )
            })?;
        let format = match rec.image.kind {
            ImageKind::Golden => "qcow2".to_owned(),
            ImageKind::Iso => "iso".to_owned(),
        };
        lab_node_proto::ImageRef::Artifact {
            image_id: rec.image.id,
            sha256,
            size_bytes: rec.image.size_bytes.unwrap_or(0),
            format,
        }
    };

    if let Some(session) = handle.v2_session() {
        let remote =
            lab_node::RemoteProvider::new(session, handle.kind, st.config.stop_timeout_secs);
        remote
            .ensure_image(image_ref, lab_node::RpcOptions::default())
            .await?;
    }

    db::audit(
        &st.db,
        Some(&user.0),
        "node.cache_warm",
        "node",
        Some(id.clone()),
        serde_json::json!({ "image_id": req.image_id, "image_name": rec.image.name }),
    )
    .await?;

    Ok(ApiJson(WarmCacheResponse {
        node_id: id,
        image_id: req.image_id,
        status: "warmed".into(),
    }))
}

/// Admin human-only: mint a short-lived one-time enrollment token (`labjoin_...`) for onboarding
/// a new worker node with zero `labd` restart (§7.3).
#[utoipa::path(
    post,
    path = "/api/nodes/join-tokens",
    tag = "host",
    request_body = CreateJoinTokenRequest,
    responses(
        (status = 201, body = CreateJoinTokenResponse),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
    )
)]
pub async fn create_join_token(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<CreateJoinTokenRequest>,
) -> AppResult<(StatusCode, ApiJson<CreateJoinTokenResponse>)> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let ttl_minutes = req.ttl_minutes.unwrap_or(DEFAULT_JOIN_TOKEN_TTL_MINUTES);
    if !(1..=MAX_JOIN_TOKEN_TTL_MINUTES).contains(&ttl_minutes) {
        return Err(LabError::invalid(
            format!("ttl_minutes must be between 1 and {MAX_JOIN_TOKEN_TTL_MINUTES}"),
            Some("Default is 15 minutes."),
        )
        .on_field("ttl_minutes")
        .into());
    }
    let suggested = req
        .suggested_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(name) = suggested
        && name.len() > 64
    {
        return Err(
            LabError::invalid("suggested_name must be at most 64 characters", None)
                .on_field("suggested_name")
                .into(),
        );
    }

    let (rec, secret) = db::create_join_token(
        &st.db,
        user.0.id,
        suggested,
        req.expected_provider,
        i64::from(ttl_minutes) * 60,
    )
    .await?;

    db::audit(
        &st.db,
        Some(&user.0),
        "node.join_token.create",
        "node_join_token",
        Some(rec.id.to_string()),
        serde_json::json!({
            "token_prefix": rec.token_prefix,
            "suggested_name": rec.suggested_name,
            "expected_provider": rec.expected_provider,
            "ttl_minutes": ttl_minutes,
        }),
    )
    .await?;

    Ok((
        StatusCode::CREATED,
        ApiJson(CreateJoinTokenResponse {
            token: join_token_to_api(rec, Some(user.0.login.clone())),
            secret,
        }),
    ))
}

/// Admin human-only: list minted one-time node join tokens (metadata and prefixes only).
#[utoipa::path(
    get,
    path = "/api/nodes/join-tokens",
    tag = "host",
    responses(
        (status = 200, body = Vec<NodeJoinTokenInfo>),
        (status = 403, body = ApiError),
    )
)]
pub async fn list_join_tokens(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<NodeJoinTokenInfo>>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    let rows = db::list_join_tokens_with_creator(&st.db).await?;
    let list = rows
        .into_iter()
        .map(|(rec, login)| join_token_to_api(rec, login))
        .collect();
    Ok(ApiJson(list))
}

/// Admin human-only: revoke/delete an unused node join token by id.
#[utoipa::path(
    delete,
    path = "/api/nodes/join-tokens/{id}",
    tag = "host",
    params(("id" = Uuid, Path, description = "Join token UUID")),
    responses(
        (status = 204, description = "Join token deleted"),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
    )
)]
pub async fn delete_join_token(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    let deleted = db::delete_join_token(&st.db, id).await?;
    if !deleted {
        return Err(LabError::not_found("Unused join token").into());
    }
    db::audit(
        &st.db,
        Some(&user.0),
        "node.join_token.delete",
        "node_join_token",
        Some(id.to_string()),
        serde_json::json!({}),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------- Unauthenticated machine-to-machine `/api/node/*` endpoints ----------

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

/// Derive the outbound WebSocket URL returned to joining workers (`wss://` for HTTPS origins,
/// `ws://` for loopback/HTTP).
///
/// Prefers configured `public_origin` first; otherwise uses `Host` and only honors
/// `X-Forwarded-Proto` when the TCP peer is in `trusted_proxies`.
fn derive_ws_url_for(
    public_origin: Option<&str>,
    listen: &str,
    trusted_proxies: &[ipnet::IpNet],
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> String {
    if let Some(origin) = public_origin {
        let trimmed = origin.trim().trim_end_matches('/');
        if let Some(rest) = trimmed.strip_prefix("https://") {
            return format!("wss://{rest}/api/node/ws");
        }
        if let Some(rest) = trimmed.strip_prefix("http://") {
            return format!("ws://{rest}/api/node/ws");
        }
    }
    if let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| !h.is_empty() && !h.contains('/') && !h.contains(char::is_whitespace))
    {
        let peer_trusted = peer.is_some_and(|p| is_trusted_proxy(p.ip(), trusted_proxies));
        let forwarded_proto = if peer_trusted {
            headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(',').next())
                .map(str::trim)
        } else {
            None
        };
        let scheme = if forwarded_proto.is_some_and(|p| p.eq_ignore_ascii_case("https")) {
            "wss"
        } else {
            "ws"
        };
        return format!("{scheme}://{host}/api/node/ws");
    }
    format!("ws://{listen}/api/node/ws")
}

/// Derive the outbound WebSocket URL returned to joining workers (`wss://` for HTTPS origins,
/// `ws://` for loopback/HTTP).
fn derive_ws_url(st: &AppState, peer: Option<SocketAddr>, headers: &HeaderMap) -> String {
    derive_ws_url_for(
        st.config.public_origin.as_deref(),
        &st.config.listen.to_string(),
        &st.trusted_proxies,
        peer,
        headers,
    )
}

/// Download the self-contained `install-node.sh` worker installer script.
///
/// Mounted unauthenticated under `/api/node/*` so operators on fresh worker hosts (including
/// behind a `/api/node/*` Cloudflare Access bypass) can download and run the installer without
/// cloning the Testlab repository.
#[utoipa::path(
    get,
    path = "/api/node/install-node.sh",
    tag = "host",
    responses(
        (status = 200, description = "Self-contained bash installer script for the signed lab-node worker binary", content_type = "text/plain"),
    )
)]
pub async fn node_install_script() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "inline; filename=\"install-node.sh\"",
            ),
        ],
        INSTALL_NODE_SCRIPT,
    )
        .into_response()
}

/// One-time worker enrollment endpoint (`POST /api/node/join`, §7.3, §8.1).
///
/// Mounted outside `require_user`:
/// - Rejects any request carrying an `Origin` header (`403`).
/// - IP rate-limited (`5 fails / 5 min`, `429` + `Retry-After`).
/// - Atomically claims `Authorization: Bearer labjoin_...` inside a single PostgreSQL transaction
///   using RFC 3339 `$now` and FK-safe insert order, minting a persistent `labnode_...` secret
///   and hydrating the node immediately in `NodeRegistry` with zero restart.
#[utoipa::path(
    post,
    path = "/api/node/join",
    tag = "host",
    request_body = NodeJoinRequest,
    responses(
        (status = 201, body = NodeJoinResponse),
        (status = 400, body = ApiError),
        (status = 401, body = ApiError),
        (status = 403, body = ApiError),
        (status = 429, body = ApiError),
    )
)]
pub async fn node_join(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Browser Origin headers are not allowed on /api/node/join",
            Some("Run `lab-node join` from the worker host without an Origin header."),
        );
    }

    let ip_key = resolve_client_ip(
        peer,
        &headers,
        &st.trusted_proxies,
        st.config.auth.cloudflare_access.is_some(),
    );
    if let Some(retry) = st.node_join_failures.is_limited(&ip_key) {
        return rate_limited_response(retry, "Too many failed authentication attempts");
    }

    let Some(raw_token) = extract_bearer(&headers) else {
        let _ = st.node_join_failures.check(&ip_key);
        return json_error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Missing join token",
            Some("Pass Authorization: Bearer labjoin_... minted by an administrator."),
        );
    };
    if !raw_token.trim().starts_with(db::JOIN_TOKEN_PREFIX) {
        let _ = st.node_join_failures.check(&ip_key);
        return json_error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Invalid join token format",
            Some("Pass Authorization: Bearer labjoin_... minted by an administrator."),
        );
    }

    let req: NodeJoinRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                &format!("Invalid join request payload: {e}"),
                Some("Upgrade lab-node to match this controller version."),
            );
        }
    };

    let max_vms = match (req.provider, req.max_vms) {
        (ProviderKind::Tart, Some(v)) if !(1..=MAX_MACOS_CONCURRENT_VMS).contains(&v) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                &format!(
                    "macOS Tart nodes allow at most {MAX_MACOS_CONCURRENT_VMS} concurrent VMs (got {v})"
                ),
                Some("Set max_vms to 1 or 2."),
            );
        }
        (ProviderKind::Tart, None) => Some(1),
        (_, other) => other,
    };

    let enrolled = db::enroll_node_with_join_token(
        &st.db,
        &JoinEnrollParams {
            raw_join_token: raw_token,
            requested_name: req.name.as_deref(),
            hostname: &req.hostname,
            provider: req.provider,
            arch: &req.arch,
            node_version: &req.node_version,
            capabilities: &req.capabilities,
            memory_reserve_mib: req.memory_reserve_mib.unwrap_or(0),
            max_vms,
            labels: &req.labels,
        },
    )
    .await;

    let (node_rec, node_token) = match enrolled {
        Ok(pair) => pair,
        Err(LabError::Unauthenticated { hint }) => {
            let _ = st.node_join_failures.check(&ip_key);
            return json_error(
                StatusCode::UNAUTHORIZED,
                "unauthenticated",
                "Join token is invalid, expired, or has already been used.",
                if hint.is_empty() {
                    Some(
                        "Mint a fresh join token from Admin -> Nodes -> Add Node in the web portal and try again.",
                    )
                } else {
                    Some(hint.as_str())
                },
            );
        }
        Err(e) => {
            return crate::error::AppError::from(e).into_response();
        }
    };

    if let Err(e) = hydrate_remote_node(&st, &node_rec).await {
        tracing::error!(node_id = %node_rec.id, error = %e, "failed to hydrate newly joined node");
        return crate::error::AppError::from(e).into_response();
    }

    let _ = db::audit(
        &st.db,
        None,
        "node.join",
        "node",
        Some(node_rec.id.clone()),
        serde_json::json!({
            "name": node_rec.name,
            "provider": node_rec.provider,
            "arch": node_rec.arch,
            "version": node_rec.version,
        }),
    )
    .await;

    let ws_url = derive_ws_url(&st, peer, &headers);
    (
        StatusCode::CREATED,
        axum::Json(NodeJoinResponse {
            node_id: node_rec.id,
            node_token,
            ws_url,
            protocol_version: lab_node_proto::PROTOCOL_VERSION,
        }),
    )
        .into_response()
}

/// Authenticate a `labnode_...` bearer token strictly against the PostgreSQL `nodes` table
/// (O(1) lookup by `token_prefix` + constant-time SHA-256 verification).
///
/// Propagates PostgreSQL / hydration errors as `Err` so transient backend failures return `500`
/// instead of being misclassified as `401` and burning `node_auth_failures`.
pub(crate) async fn authenticate_node(
    st: &AppState,
    raw_token: &str,
) -> LabResult<Option<Arc<NodeHandle>>> {
    let token = raw_token.trim();
    let Some(prefix) = db::extract_token_prefix(token, NODE_TOKEN_PREFIX) else {
        return Ok(None);
    };
    let Some(rec) = db::find_node_by_token_prefix(&st.db, &prefix).await? else {
        return Ok(None);
    };
    if !verify_node_token(token, &rec.token_hash) {
        return Ok(None);
    }
    hydrate_remote_node(st, &rec).await.map(Some)
}

/// Returns the lowercase `labnode_<8hex>` prefix only when `raw_token` has the exact syntactic
/// shape of a generated 256-bit node bearer token (`labnode_<8hex>_<43-char base64url>`).
fn plausible_node_token_prefix(raw_token: &str) -> Option<String> {
    let trimmed = raw_token.trim();
    let prefix = db::extract_token_prefix(trimmed, NODE_TOKEN_PREFIX)?;
    let (_, body) = trimmed.strip_prefix(NODE_TOKEN_PREFIX)?.split_once('_')?;
    if body.len() == 43
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some(prefix)
    } else {
        None
    }
}

fn plausible_join_token_prefix(raw_token: &str) -> Option<String> {
    let trimmed = raw_token.trim();
    let prefix = db::extract_token_prefix(trimmed, db::JOIN_TOKEN_PREFIX)?;
    let (_, body) = trimmed
        .strip_prefix(db::JOIN_TOKEN_PREFIX)?
        .split_once('_')?;
    if body.len() == 43
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some(prefix)
    } else {
        None
    }
}

/// Authenticate a machine-to-machine worker release download request (`/api/node/releases/*`):
/// accepts either an enrolled `labnode_...` bearer token OR a valid, unused, unexpired
/// `labjoin_...` join token (without consuming it) so `deploy/install-node.sh` can fetch signed
/// binaries directly from the controller before running `lab-node join`.
pub(crate) async fn require_release_download_auth(
    st: &AppState,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> Result<(), Response> {
    if headers.contains_key(header::ORIGIN) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Browser Origin headers are not allowed on /api/node/releases/*",
            Some("Connect using lab-node or install-node.sh without an Origin header."),
        ));
    }

    let ip_key = resolve_client_ip(
        peer,
        headers,
        &st.trusted_proxies,
        st.config.auth.cloudflare_access.is_some(),
    );
    let raw_bearer = extract_bearer(headers);
    let plausible_prefix = raw_bearer
        .and_then(|t| plausible_node_token_prefix(t).or_else(|| plausible_join_token_prefix(t)));
    let prefix_key = plausible_prefix
        .as_deref()
        .map(|prefix| format!("node-prefix:{ip_key}:{prefix}"));
    let rate_limit_msg = "Too many failed node authentication attempts";

    if let Some(ref pk) = prefix_key
        && let Some(retry) = st.ratelimit.node_auth_failures.is_limited(pk)
    {
        return Err(rate_limited_response(retry, rate_limit_msg));
    }

    let limited_retry = st.ratelimit.node_auth_failures.is_limited(&ip_key);
    let lockout_probe_key = limited_retry.map(|_| format!("node-lockout:{ip_key}"));
    if let Some(retry) = limited_retry {
        let probe_limited = lockout_probe_key
            .as_deref()
            .and_then(|k| st.ratelimit.node_auth_failures.is_limited(k))
            .is_some();
        if plausible_prefix.is_none() || probe_limited {
            return Err(rate_limited_response(retry, rate_limit_msg));
        }
    }

    let authed = match raw_bearer {
        Some(tok) if tok.trim().starts_with(db::JOIN_TOKEN_PREFIX) => {
            match db::verify_unused_join_token(&st.db, tok).await {
                Ok(valid) => valid,
                Err(e) => return Err(crate::error::AppError::from(e).into_response()),
            }
        }
        Some(tok) => match authenticate_node(st, tok).await {
            Ok(handle) => handle.is_some(),
            Err(e) => return Err(crate::error::AppError::from(e).into_response()),
        },
        None => false,
    };

    if !authed {
        if let Some(ref pk) = prefix_key {
            let _ = st.ratelimit.node_auth_failures.check(pk);
        }
        if let Some(retry) = limited_retry {
            if let Some(ref probe_key) = lockout_probe_key {
                let _ = st.ratelimit.node_auth_failures.check(probe_key);
                let _ = st.ratelimit.node_auth_failures.check(probe_key);
            }
            return Err(rate_limited_response(retry, rate_limit_msg));
        }
        let _ = st.ratelimit.node_auth_failures.check(&ip_key);
        return Err(json_error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Invalid or missing node bearer token",
            Some("Authenticate with a valid labnode_... or unused labjoin_... token."),
        ));
    }

    Ok(())
}

/// Machine-to-machine node route family selecting route-specific `Origin`, `401`, and `429` messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeAuthSurface {
    /// Outbound Protocol v2 worker WebSocket (`GET /api/node/ws`).
    Ws,
    /// Scoped worker artifact transfer & upload routes (`/api/node/artifacts/*`).
    Artifacts,
}

/// Authenticate a machine-to-machine worker node request on `/api/node/ws` or `/api/node/artifacts/*`:
/// - Rejects any browser `Origin` header (`403`).
/// - Enforces dedicated `node_auth_failures` IP rate limiting (`429`), isolated from human
///   `/api/*` and `/mcp` `auth_failures`.
/// - During IP lockout, hard-blocks missing/implausible tokens, rate-limited per-`(ip, prefix)`
///   tokens (e.g. a looping revoked worker), and random-prefix sprays (bounded via
///   `node-lockout:{ip}`), while allowing healthy enrolled workers carrying a valid `labnode_...`
///   token behind the same NAT/host/proxy IP to authenticate.
/// - Verifies `Authorization: Bearer labnode_...` in constant time against PostgreSQL `nodes`,
///   propagating transient DB errors as `500` instead of penalizing auth rate limits.
pub(crate) async fn require_node_request_auth(
    st: &AppState,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    surface: NodeAuthSurface,
) -> Result<Arc<NodeHandle>, Response> {
    // Only worker daemons connect here, never a browser -> reject any Origin header (CSWSH defense).
    if headers.contains_key(header::ORIGIN) {
        let msg = match surface {
            NodeAuthSurface::Ws => "Browser Origin headers are not allowed on /api/node/ws",
            NodeAuthSurface::Artifacts => {
                "Browser Origin headers are not allowed on /api/node/artifacts/*"
            }
        };
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            msg,
            Some("Connect using lab-node without an Origin header."),
        ));
    }

    let ip_key = resolve_client_ip(
        peer,
        headers,
        &st.trusted_proxies,
        st.config.auth.cloudflare_access.is_some(),
    );
    let raw_bearer = extract_bearer(headers);
    let plausible_prefix = raw_bearer.and_then(plausible_node_token_prefix);
    let prefix_key = plausible_prefix
        .as_deref()
        .map(|prefix| format!("node-prefix:{ip_key}:{prefix}"));

    let rate_limit_msg = match surface {
        NodeAuthSurface::Ws => "Too many failed authentication attempts",
        NodeAuthSurface::Artifacts => "Too many failed node authentication attempts",
    };

    // Per-(ip, token_prefix) lockout blocks a looping revoked/misconfigured worker at zero DB cost
    // without touching distinct healthy workers sharing the same IP.
    if let Some(ref pk) = prefix_key
        && let Some(retry) = st.ratelimit.node_auth_failures.is_limited(pk)
    {
        return Err(rate_limited_response(retry, rate_limit_msg));
    }

    let limited_retry = st.ratelimit.node_auth_failures.is_limited(&ip_key);
    let lockout_probe_key = limited_retry.map(|_| format!("node-lockout:{ip_key}"));
    if let Some(retry) = limited_retry {
        // Keep missing/malformed tokens and random-prefix sprays hard-blocked by IP lockout,
        // while allowing healthy enrolled workers carrying a syntactically plausible 256-bit
        // `labnode_...` token to authenticate so another misconfigured worker behind the same
        // NAT/host/proxy cannot lock them out.
        let probe_limited = lockout_probe_key
            .as_deref()
            .and_then(|k| st.ratelimit.node_auth_failures.is_limited(k))
            .is_some();
        if plausible_prefix.is_none() || probe_limited {
            return Err(rate_limited_response(retry, rate_limit_msg));
        }
    }

    let authed_handle = match raw_bearer {
        Some(tok) => match authenticate_node(st, tok).await {
            Ok(handle) => handle,
            Err(e) => return Err(crate::error::AppError::from(e).into_response()),
        },
        None => None,
    };
    let Some(handle) = authed_handle else {
        if let Some(ref pk) = prefix_key {
            let _ = st.ratelimit.node_auth_failures.check(pk);
        }
        if let Some(retry) = limited_retry {
            // Penalize failed plausible-token probes during IP lockout (2 tokens -> max 5 probes/60s)
            // so even syntactically valid random-prefix sprays cannot hammer PostgreSQL.
            if let Some(ref probe_key) = lockout_probe_key {
                let _ = st.ratelimit.node_auth_failures.check(probe_key);
                let _ = st.ratelimit.node_auth_failures.check(probe_key);
            }
            return Err(rate_limited_response(retry, rate_limit_msg));
        }
        let _ = st.ratelimit.node_auth_failures.check(&ip_key);
        let (msg, hint) = match surface {
            NodeAuthSurface::Ws => (
                "Invalid or missing remote node token",
                "Pass Authorization: Bearer labnode_... matching an enrolled compute node.",
            ),
            NodeAuthSurface::Artifacts => (
                "Invalid or missing node bearer token",
                "Authenticate with a valid labnode_... token.",
            ),
        };
        return Err(json_error(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            msg,
            Some(hint),
        ));
    };

    Ok(handle)
}

/// Outbound WebSocket endpoint for Protocol v2 worker nodes (`GET /api/node/ws`, §3.1, §8.1–8.2).
///
/// Mounted outside `require_user`; authenticates strictly with `Authorization: Bearer labnode_...`
/// against PostgreSQL `nodes`, rejects any `Origin` header (`403`), enforces dedicated
/// `node_auth_failures` IP rate limiting (`429`), and uses a dedicated `node_ws_concurrency`
/// semaphore outside `hardening.rs`'s 256-permit cap.
#[utoipa::path(
    get,
    path = "/api/node/ws",
    tag = "host",
    responses(
        (status = 101, description = "Upgraded to Protocol v2 worker control WebSocket"),
        (status = 401, body = ApiError),
        (status = 403, body = ApiError),
        (status = 429, body = ApiError),
    )
)]
pub async fn node_ws(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let handle = match require_node_request_auth(&st, peer, &headers, NodeAuthSurface::Ws).await {
        Ok(h) => h,
        Err(resp) => return resp,
    };

    let Ok(node_ws_permit) = st.node_ws_concurrency.clone().try_acquire_owned() else {
        return crate::hardening::service_unavailable_json(
            "Too many active worker node WebSocket sessions",
            "Increase node capacity or disconnect stale worker nodes.",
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
        .on_upgrade(move |socket| async move {
            let _permit = node_ws_permit;
            serve_node_ws(socket, st, handle).await;
        })
}

async fn serve_node_ws(socket: WebSocket, st: AppState, handle: Arc<NodeHandle>) {
    let node_id = handle.id.clone();
    let shutdown = st.shutdown.clone();

    // Schedule immediate post-connect sync (reconciler poke + orphan tl-golden-* build VM reap
    // + netcond drift check).
    let st_sync = st.clone();
    let handle_sync = handle.clone();
    let sync_task = st.tracker.spawn(async move {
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
        NodeTransport::Local { .. } => {
            tracing::warn!(node_id = %node_id, "rejected WebSocket session for local-only node");
        }
    }

    sync_task.abort();
    let _ = db::touch_node_last_seen(&st.db, &node_id, db::now()).await;
}

/// Decide whether a reconnecting node's reported version supersedes a stale `last_update_error`.
///
/// Clears the stale error only when the node explicitly reported a valid semver, is now
/// [`lab_core::NodeVersionStatus::UpToDate`] relative to the controller, AND meets any explicit
/// `target_version` recorded on the node handle (`node_v >= target_v`).
fn should_clear_stale_update_error(
    reported_version: Option<&str>,
    version_status: lab_core::NodeVersionStatus,
    target_version: Option<&str>,
) -> bool {
    if version_status != lab_core::NodeVersionStatus::UpToDate {
        return false;
    }
    let Some(node_v) = reported_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| semver::Version::parse(s).ok())
    else {
        return false;
    };
    if let Some(target_v) = target_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| semver::Version::parse(s).ok())
        && node_v < target_v
    {
        return false;
    }
    true
}

/// Immediate post-handshake controller actions on node connect/reconnect (§3.1, §3.2):
/// 1. Persist runtime metadata & `last_seen_at` to `nodes`.
/// 2. Reap any orphaned `tl-golden-*` build VMs belonging to dead/non-running build jobs.
/// 3. Trigger an immediate reconciler pass (`st.reconcile.notify_one()`) and netcond drift check.
pub async fn on_node_connected(st: &AppState, handle: &Arc<NodeHandle>) {
    let now = db::now();
    if let NodeTransport::RemoteV2 { session, .. } = &handle.transport {
        let snap = session.snapshot();
        let _ = db::update_node_runtime(
            &st.db,
            &handle.id,
            None,
            snap.arch.as_deref().unwrap_or(""),
            snap.target_triple.as_deref(),
            snap.version.as_deref(),
            &snap.capabilities,
            now,
        )
        .await;
        if let Ok(Some(mut rec)) = db::get_node(&st.db, &handle.id).await {
            handle.apply_record(&rec);

            // If a node had a stale `last_update_error` (e.g. from a failed controller-driven
            // update before the operator manually upgraded it) and reconnects already running at
            // `>= target_version` (`UpToDate`), clear the stale error so healthy nodes don't stay
            // stuck showing an obsolete failure.
            if rec.last_update_error.is_some()
                && !st.node_updates.is_node_restarting(&handle.id)
                && should_clear_stale_update_error(
                    snap.version.as_deref(),
                    handle.version_status(),
                    handle.node_info().target_version.as_deref(),
                )
                && let Ok(Some(cleared)) =
                    db::record_node_update_outcome(&st.db, &handle.id, None, None, true).await
            {
                rec = cleared;
                handle.apply_record(&rec);
                st.events
                    .send(crate::events::Event::Node(handle.node_info()));
            }
        }
    }

    // Reap orphaned `tl-golden-*` build VMs on node reconnect (§3.2).
    let reaped = reap_orphaned_build_vms_on_node(st, handle).await;
    for vm in reaped {
        tracing::warn!(node_id = %handle.id, vm, "reaped orphaned golden build VM on node reconnect");
    }

    st.reconcile.notify_one();
    let _ = crate::netcond::reapply_drifted(st).await;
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

/// Bridges Axum's [`WebSocket`] into `lab_node`'s zero-copy [`lab_node_proto::WsFrame`] stream/sink.
struct AxumV2WsAdapter(WebSocket);

impl Stream for AxumV2WsAdapter {
    type Item = Result<lab_node_proto::WsFrame, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.0).poll_next(cx) {
            Poll::Ready(Some(Ok(msg))) => Poll::Ready(Some(Ok(from_axum_v2_msg(msg)))),
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Sink<lab_node_proto::WsFrame> for AxumV2WsAdapter {
    type Error = axum::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_ready(cx)
    }

    fn start_send(
        mut self: Pin<&mut Self>,
        item: lab_node_proto::WsFrame,
    ) -> Result<(), Self::Error> {
        Pin::new(&mut self.0).start_send(to_axum_v2_msg(item))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.0).poll_close(cx)
    }
}

fn from_axum_v2_msg(msg: Message) -> lab_node_proto::WsFrame {
    match msg {
        Message::Text(t) => lab_node_proto::WsFrame::Text(t.to_string()),
        Message::Binary(b) => lab_node_proto::WsFrame::Binary(b),
        Message::Ping(p) => lab_node_proto::WsFrame::Ping(p),
        Message::Pong(p) => lab_node_proto::WsFrame::Pong(p),
        Message::Close(c) => lab_node_proto::WsFrame::Close(c.map(|f| f.reason.to_string())),
    }
}

fn to_axum_v2_msg(frame: lab_node_proto::WsFrame) -> Message {
    match frame {
        lab_node_proto::WsFrame::Text(t) => Message::Text(t.into()),
        lab_node_proto::WsFrame::Binary(b) => Message::Binary(b),
        lab_node_proto::WsFrame::Ping(p) => Message::Ping(p),
        lab_node_proto::WsFrame::Pong(p) => Message::Pong(p),
        lab_node_proto::WsFrame::Close(reason) => Message::Close(reason.map(|r| CloseFrame {
            code: 1000,
            reason: r.into(),
        })),
    }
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

    #[test]
    fn plausible_node_token_prefix_matches_generated_shape_only() {
        let (secret, _) = generate_node_token();
        let prefix = plausible_node_token_prefix(&secret)
            .expect("generated token must pass syntactic plausibility check");
        assert!(prefix.starts_with("labnode_"));
        assert_eq!(prefix.len(), 16);

        // Short/malformed/non-base64url/wrong-prefix tokens must be rejected at zero DB cost.
        assert!(plausible_node_token_prefix("labnode_deadbeef_short").is_none());
        assert!(plausible_node_token_prefix(&format!("lab_12345678_{}", "a".repeat(43))).is_none());
        assert!(
            plausible_node_token_prefix(&format!("labnode_12345678_{}!", "a".repeat(42))).is_none()
        );
        assert!(
            plausible_node_token_prefix(&format!("labnode_12345678_{}", "a".repeat(44))).is_none()
        );
    }

    #[test]
    fn derive_ws_url_ignores_untrusted_x_forwarded_proto() {
        let trusted = crate::ratelimit::parse_trusted_proxies(&["127.0.0.0/8".into()]).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "lab.example.com".parse().unwrap());
        headers.insert("x-forwarded-proto", "https".parse().unwrap());

        // Untrusted remote peer must NOT be able to spoof X-Forwarded-Proto.
        let untrusted_peer: SocketAddr = "203.0.113.42:44321".parse().unwrap();
        assert_eq!(
            derive_ws_url_for(
                None,
                "127.0.0.1:8080",
                &trusted,
                Some(untrusted_peer),
                &headers
            ),
            "ws://lab.example.com/api/node/ws"
        );

        // Missing peer (unknown source) fails closed and ignores X-Forwarded-Proto.
        assert_eq!(
            derive_ws_url_for(None, "127.0.0.1:8080", &trusted, None, &headers),
            "ws://lab.example.com/api/node/ws"
        );

        // Trusted proxy peer honors X-Forwarded-Proto: https.
        let trusted_peer: SocketAddr = "127.0.0.1:54321".parse().unwrap();
        assert_eq!(
            derive_ws_url_for(
                None,
                "127.0.0.1:8080",
                &trusted,
                Some(trusted_peer),
                &headers
            ),
            "wss://lab.example.com/api/node/ws"
        );

        // Configured public_origin always wins and cannot be downgraded by X-Forwarded-Proto.
        let mut downgrade_headers = HeaderMap::new();
        downgrade_headers.insert(header::HOST, "evil.example.com".parse().unwrap());
        downgrade_headers.insert("x-forwarded-proto", "http".parse().unwrap());
        assert_eq!(
            derive_ws_url_for(
                Some("https://portal.example.com/"),
                "127.0.0.1:8080",
                &trusted,
                Some(trusted_peer),
                &downgrade_headers,
            ),
            "wss://portal.example.com/api/node/ws"
        );
    }

    #[tokio::test]
    async fn node_install_script_serves_embedded_installer() {
        let resp = node_install_script().await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            Some("inline; filename=\"install-node.sh\"")
        );
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("read installer body");
        let text = std::str::from_utf8(&body).expect("utf-8 script");
        assert!(text.starts_with("#!/usr/bin/env bash\n"));
        assert_eq!(text, INSTALL_NODE_SCRIPT);
    }

    #[test]
    fn stale_update_error_clears_only_when_up_to_date_and_meets_target() {
        use lab_core::NodeVersionStatus;

        assert!(should_clear_stale_update_error(
            Some("0.1.1"),
            NodeVersionStatus::UpToDate,
            None,
        ));
        assert!(should_clear_stale_update_error(
            Some("0.1.2"),
            NodeVersionStatus::UpToDate,
            Some("0.1.1"),
        ));
        // Still below explicit target_version -> keep error.
        assert!(!should_clear_stale_update_error(
            Some("0.1.1"),
            NodeVersionStatus::UpToDate,
            Some("0.1.2"),
        ));
        // Still outdated or incompatible -> keep error.
        assert!(!should_clear_stale_update_error(
            Some("0.1.0"),
            NodeVersionStatus::UpdateAvailable,
            None,
        ));
        assert!(!should_clear_stale_update_error(
            Some("0.0.9"),
            NodeVersionStatus::Incompatible,
            None,
        ));
        // Missing or unparseable version -> never erroneously clear.
        assert!(!should_clear_stale_update_error(
            None,
            NodeVersionStatus::UpToDate,
            None,
        ));
        assert!(!should_clear_stale_update_error(
            Some("not-semver"),
            NodeVersionStatus::UpToDate,
            None,
        ));
    }
}
