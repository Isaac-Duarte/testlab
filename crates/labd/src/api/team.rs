//! WP-23: team-wide defaults admins change on the Team page: the quota new members get, and
//! how long the audit log is kept (ADR-0002 #10: a year by default). Both live in labd's
//! internal settings (not `/api/settings`, which is admin-written text). The lifecycle pass
//! deletes audit entries older than the retention ([`prune_audit`]).

use axum::extract::State;
use lab_core::{LabError, LabResult, Quota};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, AppResult};
use crate::state::AppState;

/// Settings-table key of the default quota (seeded by migration 0001).
pub const DEFAULT_QUOTA_KEY: &str = "default_quota";
/// Settings-table key of the audit log's retention, in days.
pub const AUDIT_RETENTION_KEY: &str = "audit_retention_days";
/// ADR-0002 #10: the audit log is kept for a year.
pub const DEFAULT_AUDIT_RETENTION_DAYS: u32 = 365;
pub const MIN_AUDIT_RETENTION_DAYS: u32 = 30;
pub const MAX_AUDIT_RETENTION_DAYS: u32 = 3650;

/// `GET /api/team/settings` (everyone) and the response of `PATCH` (admins).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, ts_rs::TS, PartialEq)]
#[ts(export, export_to = "../../../web/src/lib/api/types/")]
pub struct TeamSettings {
    /// The quota a person gets on their first visit. Changing it doesn't change anyone
    /// who already has one (edit them on the Team page).
    pub default_quota: Quota,
    /// Audit entries older than this many days are deleted (30 to 3650; default 365).
    pub audit_retention_days: u32,
}

/// `PATCH /api/team/settings` (admins); omitted fields are unchanged.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema, ts_rs::TS)]
#[ts(export, export_to = "../../../web/src/lib/api/types/")]
#[serde(deny_unknown_fields)]
pub struct UpdateTeamSettingsRequest {
    #[serde(default)]
    #[ts(optional)]
    pub default_quota: Option<Quota>,
    #[serde(default)]
    #[ts(optional)]
    pub audit_retention_days: Option<u32>,
}

pub async fn audit_retention_days(db: &db::Db) -> LabResult<u32> {
    Ok(db::get_setting::<u32>(db, AUDIT_RETENTION_KEY)
        .await?
        .unwrap_or(DEFAULT_AUDIT_RETENTION_DAYS))
}

async fn load(db: &db::Db) -> LabResult<TeamSettings> {
    Ok(TeamSettings {
        default_quota: db::default_quota(db).await?,
        audit_retention_days: audit_retention_days(db).await?,
    })
}

/// The same sanity limits as editing one person's quota.
pub fn check_quota(q: &Quota) -> LabResult<()> {
    if q.max_vcpus > 1024 || q.max_memory_mib > 16 * 1024 * 1024 || q.max_disk_gib > 1024 * 1024 {
        return Err(LabError::invalid(
            "That quota is unrealistically large",
            Some("Check the units: memory is in MiB, disk in GiB."),
        ));
    }
    Ok(())
}

/// Delete audit entries older than the retention; returns how many went.
pub async fn prune_audit(db: &db::Db, now: time::OffsetDateTime) -> LabResult<u64> {
    let days = audit_retention_days(db).await?;
    db::delete_audit_before(db, now - time::Duration::days(days.into())).await
}

/// The quota new members get and how long the audit log is kept.
#[utoipa::path(get, path = "/api/team/settings", tag = "admin",
    responses((status = 200, body = TeamSettings)))]
pub async fn get_team_settings(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<TeamSettings>> {
    Ok(ApiJson(load(&st.db).await?))
}

/// Admins: change the default quota for new members and the audit log's retention.
/// Audited (`team.settings`).
#[utoipa::path(patch, path = "/api/team/settings", tag = "admin",
    request_body = UpdateTeamSettingsRequest,
    responses((status = 200, body = TeamSettings), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn update_team_settings(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<UpdateTeamSettingsRequest>,
) -> AppResult<ApiJson<TeamSettings>> {
    user.require_admin()?;
    if let Some(q) = &req.default_quota {
        check_quota(q)?;
    }
    if let Some(d) = req.audit_retention_days
        && !(MIN_AUDIT_RETENTION_DAYS..=MAX_AUDIT_RETENTION_DAYS).contains(&d)
    {
        return Err(LabError::invalid(
            format!(
                "The audit log must be kept between {MIN_AUDIT_RETENTION_DAYS} and {MAX_AUDIT_RETENTION_DAYS} days"
            ),
            Some("Enter a number of days, like 365 for a year."),
        )
        .into());
    }
    let before = load(&st.db).await?;
    let mut detail = serde_json::Map::new();
    if let Some(q) = req.default_quota.filter(|q| *q != before.default_quota) {
        db::set_setting_by(&st.db, DEFAULT_QUOTA_KEY, &q, &user.0.login).await?;
        detail.insert(
            "default_quota".into(),
            serde_json::json!({ "before": before.default_quota, "after": q }),
        );
    }
    if let Some(d) = req
        .audit_retention_days
        .filter(|d| *d != before.audit_retention_days)
    {
        db::set_setting_by(&st.db, AUDIT_RETENTION_KEY, &d, &user.0.login).await?;
        detail.insert(
            "audit_retention_days".into(),
            serde_json::json!({ "before": before.audit_retention_days, "after": d }),
        );
    }
    if !detail.is_empty() {
        db::audit(
            &st.db,
            Some(&user.0),
            "team.settings",
            "team",
            None,
            serde_json::Value::Object(detail),
        )
        .await?;
    }
    Ok(ApiJson(load(&st.db).await?))
}
