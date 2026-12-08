use axum::extract::State;
use lab_core::HostCapacity;

use crate::auth::CurrentUser;
use crate::error::{ApiJson, AppResult};
use crate::state::AppState;

/// RAM, disk (of the data dir), CPU threads and GPU (if `nvidia-smi` is present).
#[utoipa::path(get, path = "/api/host/capacity", tag = "host", responses((status = 200, body = HostCapacity)))]
pub async fn capacity(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<HostCapacity>> {
    Ok(ApiJson(st.probe.capacity().await?))
}
