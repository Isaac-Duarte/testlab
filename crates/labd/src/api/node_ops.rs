//! Remote compute node operational actions and cross-node VM migration endpoints.
//!
//! * `POST /api/nodes/{id}/doctor` — run remote host diagnostics on an enrolled worker node
//!   (admin human session only; audited).
//! * `POST /api/nodes/{id}/cache/evict` — evict specific SHA-256 digests and/or all unused cached
//!   artifacts from a worker node's local cache (admin human session only; audited).
//! * `POST /api/machines/{id}/move` — migrate a VM to another compatible compute node (owner or
//!   admin; `lab:vm` token scope allowed; returns `202 Accepted` with a tracked [`Job`]).

use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{
    ApiError, EvictCacheRequest, EvictCacheResponse, Job, LabError, MoveMachineRequest,
    NodeDoctorResponse,
};
use uuid::Uuid;

use crate::artifacts::normalize_sha256;
use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::events::Event;
use crate::services::machines::move_vm;
use crate::state::AppState;

/// Admin human-only: run remote host diagnostics (`NodeRpcOp::Doctor`) on an enrolled compute
/// node and return structured pass/warn/fail check results.
#[utoipa::path(
    post,
    path = "/api/nodes/{id}/doctor",
    tag = "host",
    params(("id" = String, Path, description = "Compute node id")),
    responses(
        (status = 200, body = NodeDoctorResponse),
        (status = 403, body = ApiError, description = "Admin human session required"),
        (status = 404, body = ApiError, description = "Compute node not found"),
        (status = 409, body = ApiError, description = "Compute node is offline"),
        (status = 501, body = ApiError, description = "Node does not support remote diagnostics"),
    )
)]
pub async fn node_doctor(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<String>,
) -> AppResult<ApiJson<NodeDoctorResponse>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let handle = st
        .nodes
        .get(&id)
        .ok_or_else(|| LabError::not_found(format!("Compute node '{id}'")))?;
    let mut report = handle.doctor().await?;
    if report.node_id.is_empty() {
        report.node_id.clone_from(&id);
    }

    db::audit(
        &st.db,
        Some(&user.0),
        "node.doctor",
        "node",
        Some(id),
        user.audit_detail(serde_json::json!({
            "exit_code": report.exit_code,
            "checks": report.checks.len(),
            "summary": report.summary,
        })),
    )
    .await?;

    Ok(ApiJson(report))
}

/// Admin human-only: evict specific SHA-256 digests and/or all unused artifacts from a worker
/// node's local cache (`NodeRpcOp::EvictCache`), never removing files in active VM backing chains.
#[utoipa::path(
    post,
    path = "/api/nodes/{id}/cache/evict",
    tag = "host",
    params(("id" = String, Path, description = "Compute node id")),
    request_body = EvictCacheRequest,
    responses(
        (status = 200, body = EvictCacheResponse),
        (status = 400, body = ApiError, description = "Invalid SHA-256 digest or empty eviction target"),
        (status = 403, body = ApiError, description = "Admin human session required"),
        (status = 404, body = ApiError, description = "Compute node not found"),
        (status = 409, body = ApiError, description = "Compute node is offline"),
        (status = 501, body = ApiError, description = "Node does not support remote cache eviction"),
    )
)]
pub async fn evict_node_cache(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<EvictCacheRequest>,
) -> AppResult<ApiJson<EvictCacheResponse>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let normalized = validate_evict_request(&req)?;
    let requested_count = normalized.len();

    let handle = st
        .nodes
        .get(&id)
        .ok_or_else(|| LabError::not_found(format!("Compute node '{id}'")))?;
    let resp = handle.evict_cache(normalized, req.all_unused).await?;

    st.events.send(Event::Node(handle.node_info()));

    db::audit(
        &st.db,
        Some(&user.0),
        "node.cache_evict",
        "node",
        Some(id),
        user.audit_detail(serde_json::json!({
            "all_unused": req.all_unused,
            "requested_count": requested_count,
            "evicted_count": resp.evicted.len(),
            "skipped_in_use_count": resp.skipped_in_use.len(),
            "freed_bytes": resp.freed_bytes,
        })),
    )
    .await?;

    Ok(ApiJson(resp))
}

/// Owner or admin: migrate a machine to another compatible online compute node. Returns
/// `202 Accepted` with a tracked background job.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/move",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = MoveMachineRequest,
    responses(
        (status = 202, body = Job),
        (status = 400, body = ApiError, description = "Invalid target node, same node, or incompatible provider/OS"),
        (status = 403, body = ApiError, description = "Not owner/admin or imported machine"),
        (status = 404, body = ApiError, description = "Machine or target compute node not found"),
        (status = 409, body = ApiError, description = "Machine busy/archived/hibernated, target offline/draining, or insufficient capacity"),
        (status = 501, body = ApiError, description = "Source or target node does not support cross-node moves"),
    )
)]
pub async fn move_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<MoveMachineRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = move_vm::submit_move(&st, &user, id, req).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

fn validate_evict_request(req: &EvictCacheRequest) -> lab_core::LabResult<Vec<String>> {
    if !req.all_unused && req.sha256s.is_empty() {
        return Err(LabError::invalid(
            "Specify at least one SHA-256 digest or set all_unused to true",
            Some("Provide one or more cached SHA-256 digests, or set all_unused = true."),
        )
        .on_field("sha256s"));
    }
    let mut normalized = Vec::with_capacity(req.sha256s.len());
    for raw in &req.sha256s {
        let hex = normalize_sha256(raw).map_err(|_| {
            LabError::invalid(
                format!("Invalid SHA-256 digest {raw:?}"),
                Some("Expected 64 hexadecimal characters."),
            )
            .on_field("sha256s")
        })?;
        normalized.push(hex);
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_evict_request_checks_empty_and_normalizes_hex() {
        let err = validate_evict_request(&EvictCacheRequest::default())
            .expect_err("empty request without all_unused must fail");
        assert_eq!(err.field(), Some("sha256s"));

        let ok_all = validate_evict_request(&EvictCacheRequest {
            sha256s: Vec::new(),
            all_unused: true,
        })
        .unwrap();
        assert!(ok_all.is_empty());

        let upper = "A".repeat(64);
        let ok_sha = validate_evict_request(&EvictCacheRequest {
            sha256s: vec![upper],
            all_unused: false,
        })
        .unwrap();
        assert_eq!(ok_sha, vec!["a".repeat(64)]);

        let bad_sha = validate_evict_request(&EvictCacheRequest {
            sha256s: vec!["not-a-sha".into()],
            all_unused: false,
        })
        .expect_err("malformed sha256 must fail");
        assert_eq!(bad_sha.field(), Some("sha256s"));
    }
}
