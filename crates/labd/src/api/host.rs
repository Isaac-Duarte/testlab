//! The host: capacity for the meter and admission control, and the admin-set RAM reserve.

use axum::extract::State;
use lab_core::{HostCapacity, LabError, LabResult, StorageBackendKind, UpdateHostRequest};

use crate::auth::CurrentUser;
use crate::capacity::gib;
use crate::config::ArtifactBackend;
use crate::db;
use crate::error::{ApiJson, AppResult};
use crate::state::AppState;

/// Settings-table key of the admin override of `memory_reserve_mib` (not an API setting).
pub const MEMORY_RESERVE_KEY: &str = "memory_reserve_mib";

/// The RAM reserve in effect: the admin's override if there is one, else the config.
pub async fn memory_reserve_mib(st: &AppState) -> LabResult<u64> {
    Ok(db::get_setting::<u64>(&st.db, MEMORY_RESERVE_KEY)
        .await?
        .unwrap_or(st.config.memory_reserve_mib))
}

/// Host capacity as everything in labd should see it (with the reserve in effect).
pub async fn capacity_now(st: &AppState) -> LabResult<HostCapacity> {
    capacity_for(st, true).await
}

/// [`capacity_now`] as an admin (or a member: storage without host paths or commands).
pub async fn capacity_for(st: &AppState, admin: bool) -> LabResult<HostCapacity> {
    let mut cap = st.probe.capacity().await?;
    cap.memory_reserved_mib = memory_reserve_mib(st).await?;
    let storage = st.storage.clone();
    cap.storage = tokio::task::spawn_blocking(move || storage.report_for(admin))
        .await
        .map_err(crate::error::internal)?;
    cap.nodes = crate::api::nodes::current_nodes_for(st, admin);
    cap.storage_backend = match st.artifacts.backend() {
        ArtifactBackend::R2 => StorageBackendKind::ObjectStore,
        ArtifactBackend::LocalFs => StorageBackendKind::LocalFs,
    };
    Ok(cap)
}

/// RAM, disk (of the data dir), CPU threads, host name,
/// and each storage location (data, library, archive): free space, whether it's usable
/// now (e.g. its USB drive is mounted), and what kind of disk it's on. Members get the
/// locations without paths, devices or commands (an unusable one says to ask an admin).
#[utoipa::path(get, path = "/host/capacity", tag = "host", responses((status = 200, body = HostCapacity)))]
pub async fn capacity(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<HostCapacity>> {
    let mut cap = capacity_for(&st, user.is_operator_or_admin()).await?;
    let show_domains = crate::wifi::has_fleet_domain_visibility(&user);
    for info in &mut cap.nodes {
        crate::api::nodes::redact_node_info(info, show_domains);
    }
    Ok(ApiJson(cap))
}

/// Operators and admins: change how much RAM is always left free for non-lab services. Kept in the
/// database (survives restarts) and wins over `memory_reserve_mib` in labd's config.
#[utoipa::path(patch, path = "/host", tag = "host", request_body = UpdateHostRequest, responses((status = 200, body = HostCapacity)))]
pub async fn update_host(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<UpdateHostRequest>,
) -> AppResult<ApiJson<HostCapacity>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    if let Some(mib) = req.memory_reserve_mib {
        let cap = st.probe.capacity().await?;
        if mib > cap.memory_total_mib {
            return Err(LabError::invalid(
                format!(
                    "The reserve can't be more than the host's {} of RAM",
                    gib(cap.memory_total_mib)
                ),
                Some("Enter the reserve in MiB (16384 = 16 GiB)."),
            )
            .into());
        }
        let before = memory_reserve_mib(&st).await?;
        db::set_setting_by(&st.db, MEMORY_RESERVE_KEY, &mib, &user.0.login).await?;
        db::audit(
            &st.db,
            Some(&user.0),
            "host.update",
            "host",
            None,
            user.audit_detail(serde_json::json!({
                "memory_reserve_mib": { "before": before, "after": mib },
            })),
        )
        .await?;
    }
    Ok(ApiJson(capacity_now(&st).await?))
}
