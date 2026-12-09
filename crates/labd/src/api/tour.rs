//! WP-16: whether the signed-in person has seen the first-login tour (shown once per person,
//! restartable from Help). Kept server-side so it follows them across browsers. The
//! queries live here, not in `db.rs`: nothing else reads the `user_tours` table.

use axum::extract::State;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, AppResult, internal};
use crate::state::AppState;

/// The only tour so far. A column, so later tours (say, one for admins) need no migration.
pub const WELCOME: &str = "welcome";

/// The signed-in person's tour state.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, ts_rs::TS, PartialEq, Eq)]
#[ts(export, export_to = "../../../web/src/lib/api/types/")]
pub struct TourState {
    /// Finished or skipped it: don't show it on its own again.
    pub seen: bool,
    /// When (RFC 3339), if seen.
    pub seen_at: Option<String>,
}

/// Body of `PUT /api/me/tour`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, ts_rs::TS)]
#[ts(export, export_to = "../../../web/src/lib/api/types/")]
#[serde(deny_unknown_fields)]
pub struct SetTourRequest {
    /// `true` after finishing or skipping it; `false` to see it again on the next page load.
    pub seen: bool,
}

pub async fn load(db: &db::Db, user_id: uuid::Uuid) -> lab_core::LabResult<TourState> {
    let at: Option<String> =
        sqlx::query_scalar("SELECT seen_at FROM user_tours WHERE user_id = ?1 AND tour = ?2")
            .bind(user_id.to_string())
            .bind(WELCOME)
            .fetch_optional(db)
            .await
            .map_err(internal)?;
    Ok(TourState {
        seen: at.is_some(),
        seen_at: at,
    })
}

pub async fn set(db: &db::Db, user_id: uuid::Uuid, seen: bool) -> lab_core::LabResult<()> {
    let q = if seen {
        sqlx::query(
            "INSERT INTO user_tours (user_id, tour, seen_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(user_id, tour) DO NOTHING",
        )
        .bind(user_id.to_string())
        .bind(WELCOME)
        .bind(db::fmt_ts(db::now()))
    } else {
        sqlx::query("DELETE FROM user_tours WHERE user_id = ?1 AND tour = ?2")
            .bind(user_id.to_string())
            .bind(WELCOME)
    };
    q.execute(db).await.map_err(internal)?;
    Ok(())
}

/// Has the signed-in person seen the first-login tour?
#[utoipa::path(get, path = "/api/me/tour", tag = "me",
    responses((status = 200, body = TourState)))]
pub async fn get_tour(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<TourState>> {
    Ok(ApiJson(load(&st.db, user.0.id).await?))
}

/// Mark the tour as seen (finished or skipped), or unseen to show it again.
#[utoipa::path(put, path = "/api/me/tour", tag = "me", request_body = SetTourRequest,
    responses((status = 200, body = TourState)))]
pub async fn put_tour(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<SetTourRequest>,
) -> AppResult<ApiJson<TourState>> {
    set(&st.db, user.0.id, req.seen).await?;
    Ok(ApiJson(load(&st.db, user.0.id).await?))
}
