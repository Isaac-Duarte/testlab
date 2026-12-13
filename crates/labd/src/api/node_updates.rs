//! Worker node automatic update policies, single-node & fleet rollout endpoints, and
//! controller-hosted signed release upload/download endpoints.
//!
//! Protected human/token endpoints (`/api/nodes/*`):
//! - `GET /api/nodes/update-policy` (`lab:read` allowed)
//! - `PATCH /api/nodes/update-policy` (human admin only)
//! - `POST /api/nodes/{id}/update` (human admin only)
//! - `POST /api/nodes/updates/rollout` (human admin only)
//! - `POST /api/nodes/updates/rollout/{pause|resume|cancel}` (human admin only)
//! - `GET /api/nodes/releases` (`lab:read` allowed)
//! - `POST /api/nodes/releases` (human admin only, multipart binary + `.minisig`)
//! - `DELETE /api/nodes/releases/{version}/{target_triple}` (human admin only)
//!
//! Worker-authenticated machine-to-machine download endpoints (outside `require_user`):
//! - `GET /api/node/releases/latest` (`Authorization: Bearer labnode_...` or unused `labjoin_...`)
//! - `GET /api/node/releases/{version}/{asset}` (`Authorization: Bearer labnode_...` or unused
//!   `labjoin_...`, streams bytes directly with `200 OK` and zero redirects)

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt as _;
use lab_core::{
    ApiError, Job, LabError, LabResult, NodeReleaseAsset, NodeRolloutStatus, NodeRolloutTrigger,
    NodeUpdateOverview, NodeUpdatePolicy, NodeUpdateTrigger, StartNodeRolloutRequest,
    TriggerNodeUpdateRequest, UpdateNodeUpdatePolicyRequest,
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt as _;
use utoipa::{IntoParams, ToSchema};

use crate::api::nodes::{OptionalPeer, require_release_download_auth};
use crate::artifacts::node_release_key;
use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppError, AppResult, json_error};
use crate::services::node_updates::{
    self, MAX_RELEASE_BINARY_BYTES, MAX_RELEASE_MINISIG_BYTES, resolve_release_download,
    store_node_release_from_paths, validate_policy, validate_release_version,
    validate_target_triple,
};
use crate::state::AppState;

/// Body size limit applied to `POST /api/nodes/releases` (256 MiB binary + 64 KiB sig + multipart overhead).
pub const MAX_RELEASE_MULTIPART_BODY_BYTES: usize =
    (MAX_RELEASE_BINARY_BYTES as usize) + MAX_RELEASE_MINISIG_BYTES + 256 * 1024;

/// Maximum header block size per multipart part (16 KiB).
const MAX_PART_HEADER_BYTES: usize = 16 * 1024;

/// Inspect controller version, global node update policy, active/paused rollout, recent per-node
/// update history, and controller-hosted signed releases (`lab:read` allowed).
#[utoipa::path(
    get,
    path = "/api/nodes/update-policy",
    tag = "host",
    responses((status = 200, body = NodeUpdateOverview))
)]
pub async fn get_node_update_policy(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<NodeUpdateOverview>> {
    let policy = db::get_node_update_policy(&st.db).await?;
    let rollout = db::get_active_node_rollout(&st.db).await?;
    let recent_updates = db::list_recent_node_updates(&st.db, 50)
        .await?
        .into_iter()
        .map(|r| r.to_api())
        .collect();
    let hosted_releases = db::list_node_releases(&st.db).await?;
    Ok(ApiJson(NodeUpdateOverview {
        controller_version: env!("CARGO_PKG_VERSION").to_owned(),
        policy,
        rollout,
        recent_updates,
        hosted_releases,
    }))
}

/// Admin human-only: update the global fleet worker node update policy.
#[utoipa::path(
    patch,
    path = "/api/nodes/update-policy",
    tag = "host",
    request_body = UpdateNodeUpdatePolicyRequest,
    responses(
        (status = 200, body = NodeUpdatePolicy),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
    )
)]
pub async fn update_node_update_policy(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<UpdateNodeUpdatePolicyRequest>,
) -> AppResult<ApiJson<NodeUpdatePolicy>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let mut policy = db::get_node_update_policy(&st.db).await?;
    if let Some(mode) = req.mode {
        policy.mode = mode;
    }
    if let Some(drain_mode) = req.drain_mode {
        policy.drain_mode = drain_mode;
    }
    if let Some(window) = req.maintenance_window {
        policy.maintenance_window = Some(window);
    }
    if let Some(max_concurrent) = req.max_concurrent {
        policy.max_concurrent = max_concurrent;
    }
    if let Some(pause_on_failure) = req.pause_on_failure {
        policy.pause_on_failure = pause_on_failure;
    }
    if let Some(auto_cordon) = req.auto_cordon {
        policy.auto_cordon = auto_cordon;
    }
    if let Some(drain_timeout_secs) = req.drain_timeout_secs {
        policy.drain_timeout_secs = drain_timeout_secs;
    }

    validate_policy(&policy)?;
    db::set_node_update_policy(&st.db, &policy, Some(&user.0.login)).await?;
    st.node_updates.notify_policy_changed();

    db::audit(
        &st.db,
        Some(&user.0),
        "node.update_policy",
        "settings",
        Some(db::NODE_UPDATE_POLICY_KEY.to_owned()),
        user.audit_detail(serde_json::to_value(&policy).unwrap_or_default()),
    )
    .await?;

    Ok(ApiJson(policy))
}

/// Admin human-only: trigger an update on a single remote worker node (`202 Accepted` + [`Job`]).
#[utoipa::path(
    post,
    path = "/api/nodes/{id}/update",
    tag = "host",
    params(("id" = String, Path, description = "Compute node id")),
    request_body = TriggerNodeUpdateRequest,
    responses(
        (status = 202, body = Job),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
        (status = 409, body = ApiError),
        (status = 501, body = ApiError),
    )
)]
pub async fn trigger_node_update(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<TriggerNodeUpdateRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let job = node_updates::trigger_node_update(
        &st,
        Some(&user),
        &id,
        req,
        None,
        NodeUpdateTrigger::Manual,
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Admin human-only: start a rolling fleet worker update across eligible outdated nodes (`202 Accepted`).
#[utoipa::path(
    post,
    path = "/api/nodes/updates/rollout",
    tag = "host",
    request_body = StartNodeRolloutRequest,
    responses(
        (status = 202, body = NodeRolloutStatus),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
        (status = 409, body = ApiError),
    )
)]
pub async fn start_node_rollout(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<StartNodeRolloutRequest>,
) -> AppResult<(StatusCode, ApiJson<NodeRolloutStatus>)> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let rollout =
        node_updates::start_rollout(&st, Some(&user), req, NodeRolloutTrigger::Manual).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(rollout)))
}

/// Admin human-only: pause the active fleet node update rollout.
#[utoipa::path(
    post,
    path = "/api/nodes/updates/rollout/pause",
    tag = "host",
    responses(
        (status = 200, body = NodeRolloutStatus),
        (status = 403, body = ApiError),
        (status = 409, body = ApiError),
    )
)]
pub async fn pause_node_rollout(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<NodeRolloutStatus>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let rollout = node_updates::pause_rollout(&st, &user).await?;
    Ok(ApiJson(rollout))
}

/// Admin human-only: resume a paused fleet node update rollout.
#[utoipa::path(
    post,
    path = "/api/nodes/updates/rollout/resume",
    tag = "host",
    responses(
        (status = 200, body = NodeRolloutStatus),
        (status = 403, body = ApiError),
        (status = 409, body = ApiError),
    )
)]
pub async fn resume_node_rollout(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<NodeRolloutStatus>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let rollout = node_updates::resume_rollout(&st, &user).await?;
    Ok(ApiJson(rollout))
}

/// Admin human-only: cancel the active or paused fleet node update rollout.
#[utoipa::path(
    post,
    path = "/api/nodes/updates/rollout/cancel",
    tag = "host",
    responses(
        (status = 200, body = NodeRolloutStatus),
        (status = 403, body = ApiError),
        (status = 409, body = ApiError),
    )
)]
pub async fn cancel_node_rollout(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<NodeRolloutStatus>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let rollout = node_updates::cancel_rollout(&st, &user).await?;
    Ok(ApiJson(rollout))
}

/// List all signed `lab-node` release binaries hosted directly by the controller (`lab:read` allowed).
#[utoipa::path(
    get,
    path = "/api/nodes/releases",
    tag = "host",
    responses((status = 200, body = Vec<NodeReleaseAsset>))
)]
pub async fn list_node_releases(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<Vec<NodeReleaseAsset>>> {
    Ok(ApiJson(db::list_node_releases(&st.db).await?))
}

/// Admin human-only: upload a signed `lab-node` release binary and its `.minisig` signature as
/// `multipart/form-data` (`binary` + `minisig` fields) for zero-CI self-hosted updates.
#[utoipa::path(
    post,
    path = "/api/nodes/releases",
    tag = "host",
    responses(
        (status = 201, body = NodeReleaseAsset),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
    )
)]
pub async fn upload_node_release(
    State(st): State<AppState>,
    user: CurrentUser,
    headers: HeaderMap,
    body: Body,
) -> AppResult<(StatusCode, ApiJson<NodeReleaseAsset>)> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let boundary = extract_multipart_boundary(&headers)?;
    let parsed = parse_release_multipart(&boundary, body).await?;
    let asset = store_node_release_from_paths(
        &st.db,
        &st.artifacts,
        &parsed.filename,
        parsed.binary_tmp.path(),
        &parsed.minisig_bytes,
        Some(user.0.id),
    )
    .await?;

    db::audit(
        &st.db,
        Some(&user.0),
        "node.release.upload",
        "node_release",
        Some(format!("v{}/{}", asset.version, asset.target_triple)),
        user.audit_detail(serde_json::json!({
            "version": asset.version,
            "target_triple": asset.target_triple,
            "filename": asset.filename,
            "sha256": asset.sha256,
            "size_bytes": asset.size_bytes,
        })),
    )
    .await?;

    Ok((StatusCode::CREATED, ApiJson(asset)))
}

/// Admin human-only: delete a controller-hosted signed `lab-node` release binary and its `.minisig`.
#[utoipa::path(
    delete,
    path = "/api/nodes/releases/{version}/{target_triple}",
    tag = "host",
    params(
        ("version" = String, Path, description = "Release semver version without leading 'v'"),
        ("target_triple" = String, Path, description = "Target triple (e.g. x86_64-unknown-linux-gnu)"),
    ),
    responses(
        (status = 204, description = "Release removed"),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
    )
)]
pub async fn delete_node_release(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((raw_version, raw_triple)): ApiPath<(String, String)>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let version = validate_release_version(&raw_version)?.to_string();
    let triple = validate_target_triple(&raw_triple)?;

    let Some(removed) = db::delete_node_release(&st.db, &version, triple).await? else {
        return Err(LabError::not_found(format!("Release v{version} for {triple}")).into());
    };

    let _ = st.artifacts.delete(&removed.object_key).await;
    if let Ok(sig_key) =
        node_release_key(&removed.version, &format!("{}.minisig", removed.filename))
    {
        let _ = st.artifacts.delete(&sig_key).await;
    }

    db::audit(
        &st.db,
        Some(&user.0),
        "node.release.delete",
        "node_release",
        Some(format!("v{version}/{triple}")),
        user.audit_detail(serde_json::json!({
            "version": version,
            "target_triple": triple,
            "filename": removed.filename,
        })),
    )
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Query parameters for `GET /api/node/releases/latest`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct LatestReleaseQuery {
    /// Target triple to resolve the latest hosted release for (e.g. `x86_64-unknown-linux-gnu`).
    pub target: String,
}

/// Response payload for `GET /api/node/releases/latest`.
#[derive(Debug, Serialize, ToSchema)]
pub struct LatestReleaseResponse {
    /// Highest hosted semver available on this controller for the requested target triple.
    pub version: String,
    /// Target triple matched.
    pub target_triple: String,
    /// Release asset filename (`lab-node-v<version>-<target_triple>`).
    pub filename: String,
    /// Lowercase SHA-256 hex digest of the hosted binary.
    pub sha256: String,
}

/// Resolve the latest controller-hosted signed `lab-node` release version for a target triple
/// (`GET /api/node/releases/latest?target=<triple>`).
///
/// Mounted outside `require_user`; authenticates with `Authorization: Bearer labnode_...` or an
/// unused `labjoin_...` join token, rejects any `Origin` header (`403`), and enforces
/// `node_auth_failures` IP rate limiting.
#[utoipa::path(
    get,
    path = "/api/node/releases/latest",
    tag = "host",
    params(LatestReleaseQuery),
    responses(
        (status = 200, body = LatestReleaseResponse),
        (status = 400, body = ApiError),
        (status = 401, body = ApiError),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
    )
)]
pub async fn node_latest_release(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    ApiQuery(q): ApiQuery<LatestReleaseQuery>,
    req: Request,
) -> Response {
    if let Err(resp) = require_release_download_auth(&st, peer, req.headers()).await {
        return resp;
    }

    let triple = match validate_target_triple(&q.target) {
        Ok(t) => t,
        Err(e) => return AppError::from(e).into_response(),
    };

    let releases = match db::list_node_releases(&st.db).await {
        Ok(r) => r,
        Err(e) => return AppError::from(e).into_response(),
    };

    let best = releases
        .into_iter()
        .filter(|r| r.target_triple == triple)
        .filter_map(|r| {
            let parsed = semver::Version::parse(&r.version).ok()?;
            Some((parsed, r))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b));

    let Some((_, rec)) = best else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!("No hosted lab-node release uploaded for {triple}"),
            Some(
                "Build and upload a signed release with deploy/release-node.sh via Admin → Nodes → Updates or `labd node release import`.",
            ),
        );
    };

    ApiJson(LatestReleaseResponse {
        version: rec.version,
        target_triple: rec.target_triple,
        filename: rec.filename,
        sha256: rec.sha256,
    })
    .into_response()
}

/// Worker node machine-to-machine download for controller-hosted signed `lab-node` release
/// binaries and `.minisig` files (`GET /api/node/releases/{version}/{asset}`).
///
/// Mounted outside `require_user`; authenticates strictly with `Authorization: Bearer labnode_...`
/// or an unused `labjoin_...` join token, rejects any `Origin` header (`403`), enforces
/// `node_auth_failures` IP rate limiting, and streams bytes directly (`200 OK`, zero redirects).
#[utoipa::path(
    get,
    path = "/api/node/releases/{version}/{asset}",
    tag = "host",
    params(
        ("version" = String, Path, description = "Release version prefixed with 'v' (e.g. v0.4.0)"),
        ("asset" = String, Path, description = "Release asset filename (lab-node-v<ver>-<triple>[.minisig])"),
    ),
    responses(
        (status = 200, content_type = "application/octet-stream", description = "Signed release binary or .minisig stream"),
        (status = 400, body = ApiError),
        (status = 401, body = ApiError),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
    )
)]
pub async fn node_download_release(
    State(st): State<AppState>,
    OptionalPeer(peer): OptionalPeer,
    ApiPath((version_seg, asset)): ApiPath<(String, String)>,
    req: Request,
) -> Response {
    if let Err(resp) = require_release_download_auth(&st, peer, req.headers()).await {
        return resp;
    }

    let Some(version) = version_seg.strip_prefix('v') else {
        return AppError::from(LabError::invalid(
            format!("Release path segment {version_seg:?} must start with 'v'"),
            Some("Use /api/node/releases/v<version>/<asset>."),
        ))
        .into_response();
    };

    let found = match resolve_release_download(&st, version, &asset).await {
        Ok(f) => f,
        Err(e) => return AppError::from(e).into_response(),
    };

    let Some((size_bytes, stream)) = found else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Release asset not found on this controller",
            None,
        );
    };

    let content_type = if asset.ends_with(".minisig") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    };

    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(len_val) = HeaderValue::from_str(&size_bytes.to_string()) {
        headers.insert(header::CONTENT_LENGTH, len_val);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp
}

// =========================================================================================
// Zero-dependency streaming RFC 7578 `multipart/form-data` parser for `POST /api/nodes/releases`
// =========================================================================================

struct ParsedReleaseUpload {
    filename: String,
    binary_tmp: tempfile::NamedTempFile,
    minisig_bytes: Vec<u8>,
}

fn extract_multipart_boundary(headers: &HeaderMap) -> LabResult<String> {
    let raw = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            LabError::invalid(
                "Missing Content-Type header",
                Some("Upload releases as multipart/form-data with 'binary' and 'minisig' fields."),
            )
        })?;
    let mut parts = raw.split(';');
    let media = parts.next().map_or("", str::trim);
    if !media.eq_ignore_ascii_case("multipart/form-data") {
        return Err(LabError::invalid(
            "Content-Type must be multipart/form-data",
            Some("Upload releases using multipart/form-data with 'binary' and 'minisig' fields."),
        ));
    }
    for param in parts {
        let param = param.trim();
        if let Some((k, v)) = param.split_once('=')
            && k.trim().eq_ignore_ascii_case("boundary")
        {
            let b = v.trim().trim_matches('"');
            if !b.is_empty() && b.len() <= 200 && b.is_ascii() {
                return Ok(b.to_owned());
            }
        }
    }
    Err(LabError::invalid(
        "Missing or invalid multipart boundary parameter",
        None,
    ))
}

fn parse_content_disposition(headers_str: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut filename = None;
    for line in headers_str.split("\r\n") {
        let Some((hdr_name, hdr_val)) = line.split_once(':') else {
            continue;
        };
        if !hdr_name.trim().eq_ignore_ascii_case("content-disposition") {
            continue;
        }
        for param in hdr_val.split(';').skip(1) {
            let Some((k, v)) = param.trim().split_once('=') else {
                continue;
            };
            let val = v.trim().trim_matches('"').to_owned();
            if k.trim().eq_ignore_ascii_case("name") {
                name = Some(val);
            } else if k.trim().eq_ignore_ascii_case("filename") {
                filename = Some(val);
            }
        }
    }
    (name, filename)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

enum PartSink {
    Binary { file: tokio::fs::File, written: u64 },
    Minisig(Vec<u8>),
    Discard,
}

impl PartSink {
    async fn write_chunk(&mut self, data: &[u8]) -> LabResult<()> {
        match self {
            Self::Binary { file, written } => {
                let next = written.saturating_add(data.len() as u64);
                if next > MAX_RELEASE_BINARY_BYTES {
                    return Err(LabError::invalid(
                        format!(
                            "Release binary exceeds maximum allowed size of {MAX_RELEASE_BINARY_BYTES} bytes"
                        ),
                        None,
                    ));
                }
                file.write_all(data).await.map_err(|e| {
                    LabError::backend(format!("Couldn't write staged release binary: {e}"), None)
                })?;
                *written = next;
                Ok(())
            }
            Self::Minisig(buf) => {
                if buf.len().saturating_add(data.len()) > MAX_RELEASE_MINISIG_BYTES {
                    return Err(LabError::invalid(
                        format!(
                            "Minisign file exceeds maximum allowed size of {MAX_RELEASE_MINISIG_BYTES} bytes"
                        ),
                        None,
                    ));
                }
                buf.extend_from_slice(data);
                Ok(())
            }
            Self::Discard => Ok(()),
        }
    }
}

async fn parse_release_multipart(boundary: &str, body: Body) -> LabResult<ParsedReleaseUpload> {
    let first_delim = format!("--{boundary}").into_bytes();
    let next_delim = format!("\r\n--{boundary}").into_bytes();
    let mut stream = body.into_data_stream();

    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut eof = false;

    macro_rules! fill_more {
        () => {
            if !eof {
                match stream.next().await {
                    Some(Ok(chunk)) => buf.extend_from_slice(&chunk),
                    Some(Err(e)) => {
                        return Err(LabError::invalid(
                            format!("Failed reading upload body: {e}"),
                            None,
                        ));
                    }
                    None => eof = true,
                }
            }
        };
    }

    // 1. Seek to opening boundary `--<boundary>`
    loop {
        if let Some(pos) = find_bytes(&buf, &first_delim) {
            buf.drain(..pos + first_delim.len());
            break;
        }
        if buf.len() > MAX_PART_HEADER_BYTES {
            return Err(LabError::invalid(
                "Malformed multipart upload: opening boundary not found",
                None,
            ));
        }
        if eof {
            return Err(LabError::invalid(
                "Malformed multipart upload: unexpected end of body",
                None,
            ));
        }
        fill_more!();
    }

    let mut binary_tmp: Option<tempfile::NamedTempFile> = None;
    let mut binary_filename: Option<String> = None;
    let mut minisig_bytes: Option<Vec<u8>> = None;

    // 2. Parse parts until closing `--`
    loop {
        while buf.len() < 2 && !eof {
            fill_more!();
        }
        if buf.starts_with(b"--") {
            break;
        }
        if buf.starts_with(b"\r\n") {
            buf.drain(..2);
        } else if buf.starts_with(b"\n") {
            buf.drain(..1);
        } else {
            return Err(LabError::invalid(
                "Malformed multipart upload: expected CRLF after boundary",
                None,
            ));
        }

        // Read part headers terminated by `\r\n\r\n`.
        let header_end = loop {
            if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
                break pos;
            }
            if buf.len() > MAX_PART_HEADER_BYTES {
                return Err(LabError::invalid(
                    "Multipart part headers exceeded size limit",
                    None,
                ));
            }
            if eof {
                return Err(LabError::invalid(
                    "Malformed multipart upload: unterminated part headers",
                    None,
                ));
            }
            fill_more!();
        };

        let headers_raw = std::str::from_utf8(&buf[..header_end])
            .map_err(|_| LabError::invalid("Multipart part headers must be valid UTF-8", None))?;
        let (field_name, filename) = parse_content_disposition(headers_raw);
        buf.drain(..header_end + 4);

        let mut current_tmp: Option<tempfile::NamedTempFile> = None;
        let mut sink = match field_name.as_deref() {
            Some("binary") => {
                if binary_tmp.is_some() {
                    return Err(LabError::invalid(
                        "Duplicate 'binary' field in multipart upload",
                        None,
                    ));
                }
                let tmp =
                    tokio::task::spawn_blocking(|| -> std::io::Result<tempfile::NamedTempFile> {
                        let tmp = tempfile::NamedTempFile::new()?;
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt as _;
                            std::fs::set_permissions(
                                tmp.path(),
                                std::fs::Permissions::from_mode(0o600),
                            )?;
                        }
                        Ok(tmp)
                    })
                    .await
                    .map_err(|e| LabError::Other(format!("temp file task failed: {e}").into()))?
                    .map_err(|e| {
                        LabError::backend(
                            format!("Couldn't create temp file for release upload: {e}"),
                            None,
                        )
                    })?;
                let file = tokio::fs::OpenOptions::new()
                    .write(true)
                    .open(tmp.path())
                    .await
                    .map_err(|e| {
                        LabError::backend(
                            format!("Couldn't open release temp file for write: {e}"),
                            None,
                        )
                    })?;
                current_tmp = Some(tmp);
                binary_filename = filename;
                PartSink::Binary { file, written: 0 }
            }
            Some("minisig") => {
                if minisig_bytes.is_some() {
                    return Err(LabError::invalid(
                        "Duplicate 'minisig' field in multipart upload",
                        None,
                    ));
                }
                PartSink::Minisig(Vec::new())
            }
            _ => PartSink::Discard,
        };

        // Stream part body until `\r\n--<boundary>`.
        loop {
            if let Some(pos) = find_bytes(&buf, &next_delim) {
                if pos > 0 {
                    sink.write_chunk(&buf[..pos]).await?;
                }
                buf.drain(..pos + next_delim.len());
                break;
            }
            if eof {
                return Err(LabError::invalid(
                    "Malformed multipart upload: missing closing boundary",
                    None,
                ));
            }
            // Flush safe prefix leaving `next_delim.len() - 1` tail bytes in case delimiter spans chunks.
            let keep = next_delim.len().saturating_sub(1);
            if buf.len() > keep {
                let flush_len = buf.len() - keep;
                sink.write_chunk(&buf[..flush_len]).await?;
                buf.drain(..flush_len);
            }
            fill_more!();
        }

        match sink {
            PartSink::Binary { mut file, .. } => {
                file.flush().await.map_err(|e| {
                    LabError::backend(format!("Couldn't flush release temp file: {e}"), None)
                })?;
                file.sync_all().await.map_err(|e| {
                    LabError::backend(format!("Couldn't sync release temp file: {e}"), None)
                })?;
                binary_tmp = current_tmp;
            }
            PartSink::Minisig(bytes) => {
                minisig_bytes = Some(bytes);
            }
            PartSink::Discard => {}
        }
    }

    let binary_tmp = binary_tmp.ok_or_else(|| {
        LabError::invalid(
            "Missing 'binary' file field in multipart upload",
            Some("Include both 'binary' and 'minisig' file fields."),
        )
        .on_field("binary")
    })?;
    let filename = binary_filename
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            LabError::invalid(
                "Uploaded 'binary' part is missing a filename",
                Some("Name the binary lab-node-v<version>-<target_triple>."),
            )
            .on_field("binary")
        })?;
    let minisig_bytes = minisig_bytes.ok_or_else(|| {
        LabError::invalid(
            "Missing 'minisig' file field in multipart upload",
            Some("Include both 'binary' and 'minisig' file fields."),
        )
        .on_field("minisig")
    })?;

    Ok(ParsedReleaseUpload {
        filename,
        binary_tmp,
        minisig_bytes,
    })
}
