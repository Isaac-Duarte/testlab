//! Telemetry history (`/api/nodes/{id}/metrics`, `/api/machines/{id}/metrics`), authenticated
//! Prometheus metrics export (`/metrics`), deep readiness (`/api/health/ready`), and admin
//! system health (`/api/system/health`).

use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use lab_core::{
    ComponentHealth, ComponentStatus, LabError, MachineMetricsHistory, NodeMetricsHistory,
    NodeRolloutState, NodeStatus, NodeVersionStatus, StorageKind, SystemHealthReport,
};
use serde::Deserialize;
use time::OffsetDateTime;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::state::AppState;

const DB_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const GUACD_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Query parameters for time-series metric history endpoints.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MetricsQuery {
    /// Maximum number of most recent samples to return (default 360, max 360).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Return recent in-memory performance telemetry points for one compute node.
#[utoipa::path(
    get,
    path = "/api/nodes/{id}/metrics",
    tag = "host",
    params(
        ("id" = String, Path, description = "Compute node identifier"),
        MetricsQuery
    ),
    responses(
        (status = 200, body = NodeMetricsHistory),
        (status = 404, body = lab_core::ApiError, description = "Compute node not found"),
    )
)]
pub async fn node_metrics(
    State(st): State<AppState>,
    _user: CurrentUser,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<MetricsQuery>,
) -> AppResult<ApiJson<NodeMetricsHistory>> {
    if st.nodes.get(&id).is_none() {
        return Err(LabError::not_found(format!("Compute node '{id}'")).into());
    }
    Ok(ApiJson(st.telemetry.node_history(&id, q.limit)))
}

/// Return recent in-memory CPU, memory, and disk telemetry points for one machine.
#[utoipa::path(
    get,
    path = "/api/machines/{id}/metrics",
    tag = "machines",
    params(
        ("id" = Uuid, Path, description = "Machine identifier"),
        MetricsQuery
    ),
    responses(
        (status = 200, body = MachineMetricsHistory),
        (status = 403, body = lab_core::ApiError, description = "Token prefix or visibility restriction"),
        (status = 404, body = lab_core::ApiError, description = "Machine not found"),
    )
)]
pub async fn machine_metrics(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<MetricsQuery>,
) -> AppResult<ApiJson<MachineMetricsHistory>> {
    // Reuses `get_machine` to enforce visibility and API token `machine_prefix` / imported rules.
    let _ = crate::services::machines::get_machine(&st, &user, id).await?;
    Ok(ApiJson(st.telemetry.machine_history(id, q.limit)))
}

/// Export fleet, node, machine, job, and console metrics in Prometheus text exposition format.
#[utoipa::path(
    get,
    path = "/metrics",
    tag = "host",
    responses(
        (status = 200, content_type = "text/plain; version=0.0.4; charset=utf-8", body = String),
        (status = 401, body = lab_core::ApiError, description = "Authentication required"),
    )
)]
pub async fn prometheus_metrics(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<Response> {
    let body = crate::telemetry::render_prometheus(&st).await?;
    Ok((
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response())
}

/// Deep readiness probe checking PostgreSQL, leader lock liveness, `guacd`, storage, and nodes.
///
/// Returns `200 OK` when the controller is `ok` or `degraded`, and `503 Service Unavailable`
/// when a critical control-plane dependency (PostgreSQL or the leader lock) is `down`.
#[utoipa::path(
    get,
    path = "/api/health/ready",
    tag = "host",
    responses(
        (status = 200, body = SystemHealthReport, description = "Controller is ready (ok or degraded)"),
        (status = 503, body = SystemHealthReport, description = "Critical control-plane component is down"),
    )
)]
pub async fn health_ready(State(st): State<AppState>) -> (StatusCode, ApiJson<SystemHealthReport>) {
    let report = probe_system_health(&st, false).await;
    let code = if report.status == ComponentStatus::Down {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (code, ApiJson(report))
}

/// Detailed control-plane and subsystem health report for administrators (human session only).
#[utoipa::path(
    get,
    path = "/api/system/health",
    tag = "host",
    responses(
        (status = 200, body = SystemHealthReport),
        (status = 403, body = lab_core::ApiError, description = "Admin human session required"),
    )
)]
pub async fn system_health(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<SystemHealthReport>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    Ok(ApiJson(probe_system_health(&st, true).await))
}

/// Run bounded subsystem probes and assemble a [`SystemHealthReport`].
///
/// When `detailed` is `false` (unauthenticated readiness probe), host paths, addresses, and raw
/// backend error strings are omitted so internal topology is never leaked.
pub async fn probe_system_health(st: &AppState, detailed: bool) -> SystemHealthReport {
    let mut components = Vec::with_capacity(5);

    // 1. PostgreSQL reachability (`SELECT 1`).
    let db_started = Instant::now();
    let db_probe = tokio::time::timeout(
        DB_PROBE_TIMEOUT,
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&st.db),
    )
    .await;
    let db_latency = u64::try_from(db_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let db_component = match db_probe {
        Ok(Ok(_)) => ComponentHealth {
            name: "database".into(),
            status: ComponentStatus::Ok,
            latency_ms: Some(db_latency),
            detail: detailed.then(|| "PostgreSQL responding".into()),
        },
        Ok(Err(e)) => ComponentHealth {
            name: "database".into(),
            status: ComponentStatus::Down,
            latency_ms: Some(db_latency),
            detail: Some(if detailed {
                format!("PostgreSQL query failed: {e}")
            } else {
                "Database unavailable".into()
            }),
        },
        Err(_) => ComponentHealth {
            name: "database".into(),
            status: ComponentStatus::Down,
            latency_ms: Some(db_latency),
            detail: Some("Database probe timed out".into()),
        },
    };
    let db_down = db_component.status == ComponentStatus::Down;
    components.push(db_component);

    // 2. Single-active leader lock liveness (leader loss cancels `st.shutdown`).
    let leader_down = st.shutdown.is_cancelled();
    components.push(ComponentHealth {
        name: "leader".into(),
        status: if leader_down {
            ComponentStatus::Down
        } else {
            ComponentStatus::Ok
        },
        latency_ms: Some(0),
        detail: if leader_down {
            Some("Controller is shutting down or lost leader lock".into())
        } else if detailed {
            Some("Leader session active".into())
        } else {
            None
        },
    });

    // 3. `guacd` browser console daemon TCP reachability (non-fatal degraded when unreachable).
    let guacd_addr = st.config.guacd_addr.trim();
    let guacd_component = if guacd_addr.is_empty() {
        ComponentHealth {
            name: "guacd".into(),
            status: ComponentStatus::Degraded,
            latency_ms: None,
            detail: Some("Browser console daemon not configured".into()),
        }
    } else {
        let started = Instant::now();
        let res = tokio::time::timeout(
            GUACD_PROBE_TIMEOUT,
            tokio::net::TcpStream::connect(guacd_addr),
        )
        .await;
        let latency = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match res {
            Ok(Ok(_stream)) => ComponentHealth {
                name: "guacd".into(),
                status: ComponentStatus::Ok,
                latency_ms: Some(latency),
                detail: detailed.then(|| format!("Reachable at {guacd_addr}")),
            },
            Ok(Err(e)) => ComponentHealth {
                name: "guacd".into(),
                status: ComponentStatus::Degraded,
                latency_ms: Some(latency),
                detail: Some(if detailed {
                    format!("Unreachable at {guacd_addr}: {e}")
                } else {
                    "Console relay unreachable".into()
                }),
            },
            Err(_) => ComponentHealth {
                name: "guacd".into(),
                status: ComponentStatus::Degraded,
                latency_ms: Some(latency),
                detail: Some("Console relay probe timed out".into()),
            },
        }
    };
    components.push(guacd_component);

    // 4. Artifact / local storage locations availability.
    let storage = st.storage.clone();
    let storage_started = Instant::now();
    let storage_report = tokio::task::spawn_blocking(move || storage.report_for(detailed)).await;
    let storage_latency = u64::try_from(storage_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let storage_component = match storage_report {
        Ok(locs) => {
            let unavailable: Vec<&'static str> = locs
                .iter()
                .filter(|l| !l.available)
                .map(|l| match l.kind {
                    StorageKind::Data => "data",
                    StorageKind::Library => "library",
                    StorageKind::Archive => "archive",
                })
                .collect();
            if unavailable.is_empty() {
                ComponentHealth {
                    name: "storage".into(),
                    status: ComponentStatus::Ok,
                    latency_ms: Some(storage_latency),
                    detail: detailed.then(|| {
                        let backend = match st.config.artifacts.backend {
                            crate::config::ArtifactBackend::R2 => "R2 object storage",
                            crate::config::ArtifactBackend::LocalFs => "Local filesystem",
                        };
                        format!("{backend} ({} locations available)", locs.len())
                    }),
                }
            } else {
                ComponentHealth {
                    name: "storage".into(),
                    status: ComponentStatus::Degraded,
                    latency_ms: Some(storage_latency),
                    detail: Some(format!("Unavailable storage: {}", unavailable.join(", "))),
                }
            }
        }
        Err(_) => ComponentHealth {
            name: "storage".into(),
            status: ComponentStatus::Degraded,
            latency_ms: Some(storage_latency),
            detail: Some("Storage probe failed".into()),
        },
    };
    components.push(storage_component);

    // 5. Compute node fleet status (non-fatal degraded when nodes are offline, incompatible,
    // none enrolled, or an active fleet rollout is paused on failure).
    let nodes = st.nodes.all_node_infos();
    let total_nodes = nodes.len();
    let online_nodes = nodes
        .iter()
        .filter(|n| n.status == NodeStatus::Online)
        .count();
    let incompatible_nodes = nodes
        .iter()
        .filter(|n| n.version_status == NodeVersionStatus::Incompatible)
        .count();
    let paused_rollout = crate::db::get_active_node_rollout(&st.db)
        .await
        .ok()
        .flatten()
        .filter(|r| r.state == NodeRolloutState::Paused);
    let (nodes_status, nodes_detail) = if total_nodes == 0 {
        (
            ComponentStatus::Degraded,
            "No compute nodes enrolled".to_owned(),
        )
    } else {
        let mut notes = vec![format!("{online_nodes}/{total_nodes} compute nodes online")];
        if incompatible_nodes > 0 {
            notes.push(format!("{incompatible_nodes} incompatible"));
        }
        if let Some(ref rollout) = paused_rollout {
            let reason = rollout.pause_reason.as_deref().unwrap_or("paused");
            notes.push(format!("fleet update rollout paused ({reason})"));
        }
        let degraded =
            online_nodes < total_nodes || incompatible_nodes > 0 || paused_rollout.is_some();
        (
            if degraded {
                ComponentStatus::Degraded
            } else {
                ComponentStatus::Ok
            },
            notes.join("; "),
        )
    };
    components.push(ComponentHealth {
        name: "nodes".into(),
        status: nodes_status,
        latency_ms: Some(0),
        detail: Some(nodes_detail),
    });

    let overall = if db_down || leader_down {
        ComponentStatus::Down
    } else if components.iter().any(|c| c.status != ComponentStatus::Ok) {
        ComponentStatus::Degraded
    } else {
        ComponentStatus::Ok
    };

    SystemHealthReport {
        status: overall,
        version: if detailed {
            env!("CARGO_PKG_VERSION").to_owned()
        } else {
            String::new()
        },
        uptime_secs: st.lifecycle.uptime_secs(),
        components,
        checked_at: OffsetDateTime::now_utc(),
    }
}
