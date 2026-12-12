//! HTTP handlers for headless background `.guac` recording and `JSONL` trajectory logs:
//!
//! * `POST /api/machines/{id}/recordings/headless/start` — start background read-only `.guac` capture
//! * `POST /api/machines/{id}/recordings/headless/stop` — stop active background `.guac` capture
//! * `GET  /api/recordings/{id}/trajectory` — list trajectory events synchronized to a recording
//! * `GET  /api/machines/{id}/trajectory` — list recent trajectory events for a machine

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::routing::{get, post};
use lab_core::{LabError, TrajectoryEvent};
use serde::Deserialize;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::services::trajectory::{
    self, StartHeadlessRecordingRequest, StartHeadlessRecordingResponse,
    StopHeadlessRecordingResponse,
};
use crate::state::AppState;

/// Sub-router mounting headless recording and trajectory endpoints.
pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/machines/{id}/recordings/headless/start",
            post(start_headless_recording),
        )
        .route(
            "/machines/{id}/recordings/headless/stop",
            post(stop_headless_recording),
        )
        .route("/recordings/{id}/trajectory", get(recording_trajectory))
        .route("/machines/{id}/trajectory", get(machine_trajectory))
}

/// Optional pagination limit for trajectory queries.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TrajectoryQuery {
    /// Maximum number of events to return.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Start a headless background read-only `.guac` recording on a running machine.
#[utoipa::path(
    post,
    path = "/api/machines/{id}/recordings/headless/start",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body(content = Option<StartHeadlessRecordingRequest>),
    responses(
        (status = 200, body = StartHeadlessRecordingResponse),
        (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError, description = "Machine not running or already recording"),
        (status = 502, body = lab_core::ApiError, description = "guacd unreachable or handshake failed"),
    )
)]
pub async fn start_headless_recording(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<StartHeadlessRecordingResponse>> {
    let req: StartHeadlessRecordingRequest = if body.iter().all(u8::is_ascii_whitespace) {
        StartHeadlessRecordingRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            LabError::invalid(
                format!("Invalid request body: {e}"),
                Some("Send {} or {\"protocol\": \"vnc\"}."),
            )
        })?
    };
    Ok(ApiJson(
        trajectory::start_headless_recording(&st, &user, id, &req).await?,
    ))
}

/// Stop an active headless background `.guac` recording on a machine (idempotent).
#[utoipa::path(
    post,
    path = "/api/machines/{id}/recordings/headless/stop",
    tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses(
        (status = 200, body = StopHeadlessRecordingResponse),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError),
    )
)]
pub async fn stop_headless_recording(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<StopHeadlessRecordingResponse>> {
    Ok(ApiJson(
        trajectory::stop_headless_recording(&st, &user, id).await?,
    ))
}

/// Return the intent-annotated `JSONL` trajectory events paired with a `.guac` recording.
#[utoipa::path(
    get,
    path = "/api/recordings/{id}/trajectory",
    tag = "machines",
    params(
        ("id" = Uuid, Path, description = "Recording id"),
        TrajectoryQuery,
    ),
    responses(
        (status = 200, body = Vec<TrajectoryEvent>),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError),
    )
)]
pub async fn recording_trajectory(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<TrajectoryQuery>,
) -> AppResult<ApiJson<Vec<TrajectoryEvent>>> {
    Ok(ApiJson(
        trajectory::list_recording_trajectory(&st, &user, id, q.limit).await?,
    ))
}

/// Return recent intent-annotated trajectory events for a machine in chronological order.
#[utoipa::path(
    get,
    path = "/api/machines/{id}/trajectory",
    tag = "machines",
    params(
        ("id" = Uuid, Path, description = "Machine id"),
        TrajectoryQuery,
    ),
    responses(
        (status = 200, body = Vec<TrajectoryEvent>),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError),
    )
)]
pub async fn machine_trajectory(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<TrajectoryQuery>,
) -> AppResult<ApiJson<Vec<TrajectoryEvent>>> {
    Ok(ApiJson(
        trajectory::list_machine_trajectory(&st, &user, id, q.limit).await?,
    ))
}
