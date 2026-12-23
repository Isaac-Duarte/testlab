//! The `/api` router and its OpenAPI document.

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::IntoResponse;
use lab_core::{ApiError, Health};
use utoipa::OpenApi;
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouterExt as _};
use utoipa_axum::routes;

use crate::error::ApiJson;
use crate::state::AppState;

pub mod archive;
pub mod artifacts;
pub mod auth;
pub mod battery;
pub mod console;
pub mod events;
pub mod groups;
pub mod guest;
pub mod hitl;
pub mod host;
pub mod images;
pub mod jobs;
pub mod lifecycle;
pub mod machines;
pub mod mcp;
pub mod network;
pub mod node_ops;
pub mod node_updates;
pub mod nodes;
pub mod packs;
pub mod recordings;
pub mod retention;
pub mod runbooks;
pub mod settings;
pub mod snapshots;
pub mod team;
pub mod telemetry;
pub mod thermal;
pub mod tokens;
pub mod tour;
pub mod trajectory;
pub mod users;
pub mod webhooks;
pub mod wifi;

/// Default body size cap for `/api/*` requests (1 MiB).
const DEFAULT_API_BODY_LIMIT_BYTES: usize = 1024 * 1024;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Testlab API",
        description = "labd JSON API. Human browser sessions authenticate via local accounts \
                       (with optional TOTP 2FA) or OIDC; \
                       CLI (`labctl`) and remote MCP (`/mcp`) clients authenticate via scoped \
                       Bearer API tokens. Every non-2xx response body is an ApiError.",
    ),
    components(schemas(ApiError)),
    tags(
        (name = "auth", description = "Built-in invite-only local authentication, TOTP 2FA, sessions, and OIDC"),
        (name = "me", description = "The signed-in user"),
        (name = "tokens", description = "Scoped Bearer API tokens (human sessions only)"),
        (name = "machines", description = "Test machines"),
        (name = "snapshots", description = "Machine snapshots"),
        (name = "jobs", description = "Long-running operations"),
        (name = "admin", description = "Users, team defaults and the audit log (admins)"),
        (name = "users", description = "Active user directory"),
        (name = "groups", description = "Project/team groups and group memberships"),
        (name = "host", description = "Host capacity, the RAM reserve, expiry and idle stop"),
        (name = "settings", description = "Org settings such as admin-written help text"),
        (name = "events", description = "Live updates (Server-Sent Events)"),
        (name = "images", description = "OS catalog and image library"),
        (name = "packs", description = "Generic software packs, profiles, artifacts, and machine software lifecycle"),
        (name = "runbooks", description = "Admin-authored standalone guest runbook scripts"),
    )
)]
struct ApiMeta;

/// Machine-readable OpenAPI 3.1 document auto-collected from the live `/api/*` and `/metrics` routers.
pub struct ApiDoc;

impl OpenApi for ApiDoc {
    fn openapi() -> utoipa::openapi::OpenApi {
        let (_, doc) = OpenApiRouter::with_openapi(ApiMeta::openapi())
            .nest(
                "/api",
                protected_openapi_router().merge(public_openapi_router()),
            )
            .routes(routes!(telemetry::prometheus_metrics))
            .split_for_parts();
        doc
    }
}

fn protected_openapi_router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(users::me))
        .routes(routes!(tour::get_tour, tour::put_tour))
        .routes(routes!(auth::logout))
        .routes(routes!(auth::list_sessions))
        .routes(routes!(auth::revoke_session))
        .routes(routes!(auth::me_security))
        .routes(routes!(auth::change_password))
        .routes(routes!(auth::totp_setup))
        .routes(routes!(auth::totp_confirm))
        .routes(routes!(auth::totp_disable))
        .routes(routes!(auth::list_invites, auth::create_invite))
        .routes(routes!(auth::revoke_invite))
        .routes(routes!(tokens::list_tokens, tokens::create_token))
        .routes(routes!(tokens::revoke_token))
        .routes(routes!(openapi_json))
        .routes(routes!(users::list_users))
        .routes(routes!(users::user_directory))
        .routes(routes!(users::update_user))
        .routes(routes!(groups::list_groups, groups::create_group))
        .routes(routes!(
            groups::get_group,
            groups::update_group,
            groups::delete_group
        ))
        .routes(routes!(
            groups::list_group_members,
            groups::add_group_member
        ))
        .routes(routes!(
            groups::update_group_member,
            groups::remove_group_member
        ))
        .routes(routes!(auth::set_user_disabled))
        .routes(routes!(auth::enable_user))
        .routes(routes!(auth::admin_reset_totp))
        .routes(routes!(auth::admin_reset_password))
        .routes(routes!(users::list_audit))
        .routes(routes!(team::get_team_settings, team::update_team_settings))
        .routes(routes!(host::update_host))
        .routes(routes!(host::capacity))
        .routes(routes!(
            retention::get_retention,
            retention::update_retention
        ))
        .routes(routes!(retention::run_retention))
        .routes(routes!(telemetry::system_health))
        .routes(routes!(webhooks::list_webhooks, webhooks::create_webhook))
        .routes(routes!(
            webhooks::get_webhook,
            webhooks::update_webhook,
            webhooks::delete_webhook
        ))
        .routes(routes!(webhooks::test_webhook))
        .routes(routes!(webhooks::list_webhook_deliveries))
        .routes(routes!(nodes::list_nodes))
        .routes(routes!(
            node_updates::get_node_update_policy,
            node_updates::update_node_update_policy
        ))
        .routes(
            routes!(
                node_updates::list_node_releases,
                node_updates::upload_node_release
            )
            .layer(DefaultBodyLimit::max(
                node_updates::MAX_RELEASE_MULTIPART_BODY_BYTES,
            )),
        )
        .routes(routes!(node_updates::delete_node_release))
        .routes(routes!(node_updates::start_node_rollout))
        .routes(routes!(node_updates::pause_node_rollout))
        .routes(routes!(node_updates::resume_node_rollout))
        .routes(routes!(node_updates::cancel_node_rollout))
        .routes(routes!(nodes::list_join_tokens, nodes::create_join_token))
        .routes(routes!(nodes::delete_join_token))
        .routes(routes!(
            nodes::get_node,
            nodes::update_node,
            nodes::delete_node
        ))
        .routes(routes!(node_updates::trigger_node_update))
        .routes(routes!(nodes::revoke_node))
        .routes(routes!(nodes::drain_node_vms))
        .routes(routes!(nodes::warm_node_cache))
        .routes(routes!(node_ops::evict_node_cache))
        .routes(routes!(node_ops::node_doctor))
        .routes(routes!(telemetry::node_metrics))
        .routes(routes!(
            lifecycle::get_lifecycle,
            lifecycle::update_lifecycle
        ))
        .routes(routes!(settings::get_setting, settings::put_setting))
        .routes(routes!(machines::list_machines, machines::create_machine))
        .routes(routes!(
            machines::get_machine,
            machines::update_machine,
            machines::delete_machine
        ))
        .routes(routes!(machines::create_machines))
        .routes(routes!(network::options))
        .routes(routes!(network::set_network))
        .routes(routes!(thermal::presets))
        .routes(routes!(
            thermal::get_thermal,
            thermal::set_thermal,
            thermal::patch_thermal
        ))
        .routes(routes!(battery::presets))
        .routes(routes!(
            battery::get_battery,
            battery::set_battery,
            battery::patch_battery
        ))
        .routes(routes!(wifi::adapters))
        .routes(routes!(
            wifi::get_wifi,
            wifi::attach_wifi,
            wifi::detach_wifi
        ))
        .routes(routes!(machines::start_machine))
        .routes(routes!(machines::stop_machine))
        .routes(routes!(machines::hibernate_machine))
        .routes(routes!(machines::reboot_machine))
        .routes(routes!(machines::resize_machine))
        .routes(routes!(machines::clone_machine))
        .routes(routes!(machines::transfer_machine))
        .routes(routes!(node_ops::move_machine))
        .routes(routes!(telemetry::machine_metrics))
        .routes(routes!(machines::list_media, machines::attach_media))
        .routes(routes!(machines::eject_media))
        .routes(routes!(lifecycle::set_expiry))
        .routes(routes!(lifecycle::set_keep_running))
        .routes(routes!(archive::archive_machine))
        .routes(routes!(archive::restore_machine))
        .routes(routes!(console::open_console))
        .routes(routes!(console::console_ws))
        .routes(routes!(recordings::list_recordings))
        .routes(routes!(recordings::stream_recording))
        .routes(routes!(recordings::delete_recording))
        .merge(guest::router())
        .routes(routes!(
            snapshots::list_snapshots,
            snapshots::create_snapshot
        ))
        .routes(routes!(snapshots::delete_snapshot))
        .routes(routes!(snapshots::revert_snapshot))
        .routes(routes!(jobs::list_machine_jobs))
        .routes(routes!(users::list_machine_audit))
        .routes(routes!(jobs::list_jobs))
        .routes(routes!(jobs::get_job))
        .routes(routes!(jobs::job_log))
        .routes(routes!(jobs::cancel_job))
        .routes(routes!(events::events))
        .routes(routes!(images::catalog))
        .routes(routes!(images::list_images))
        .routes(routes!(images::download_image))
        .routes(routes!(images::register_image))
        .routes(routes!(images::build_image))
        .routes(routes!(artifacts::start_iso_upload))
        .routes(
            routes!(
                artifacts::patch_iso_upload_chunk,
                artifacts::head_iso_upload
            )
            .layer(DefaultBodyLimit::max(artifacts::MAX_CHUNK_BODY_BYTES)),
        )
        .routes(routes!(artifacts::sign_iso_upload_parts))
        .routes(routes!(artifacts::complete_iso_upload))
        .routes(routes!(archive::list_backups))
        .routes(routes!(archive::restore_image))
        .routes(routes!(archive::backup_image))
        .routes(routes!(images::delete_image, images::update_image))
        .routes(routes!(images::make_image))
        .routes(routes!(images::build_log))
        .routes(routes!(console::open_build_console))
        .routes(routes!(images::machine_login))
        // Software Packs (§9.8)
        .routes(routes!(packs::list_packs, packs::create_pack))
        .routes(routes!(packs::import_pack))
        .routes(routes!(packs::sync_packs))
        .routes(routes!(artifacts::start_pack_upload))
        .routes(
            routes!(
                artifacts::patch_pack_upload_chunk,
                artifacts::head_pack_upload
            )
            .layer(DefaultBodyLimit::max(artifacts::MAX_CHUNK_BODY_BYTES)),
        )
        .routes(routes!(artifacts::sign_pack_upload_parts))
        .routes(routes!(artifacts::complete_pack_upload))
        .routes(routes!(
            packs::get_pack,
            packs::update_pack,
            packs::delete_pack
        ))
        .routes(routes!(packs::export_pack))
        .routes(routes!(packs::download_pack_artifact))
        // Pack Profiles (§9.8)
        .routes(routes!(packs::list_profiles, packs::create_profile))
        .routes(routes!(
            packs::get_profile,
            packs::update_profile,
            packs::delete_profile
        ))
        .routes(routes!(packs::reveal_secret))
        .routes(routes!(packs::download_profile_artifact))
        // Per-machine Software Packs (§9.8)
        .routes(routes!(packs::list_machine_packs))
        .routes(routes!(packs::install_pack))
        .routes(routes!(packs::uninstall_pack))
        .routes(routes!(packs::check_pack))
        .routes(routes!(packs::collect_pack_logs))
        .routes(routes!(packs::download_pack_logs))
        .routes(routes!(packs::guided_step))
        .routes(routes!(packs::guided_complete))
        .routes(routes!(packs::run_pack_action))
        // Standalone Runbook Scripts (§9.8)
        .routes(routes!(runbooks::list_runbooks, runbooks::create_runbook))
        .routes(routes!(runbooks::import_runbook))
        .routes(routes!(
            runbooks::get_runbook,
            runbooks::update_runbook,
            runbooks::delete_runbook
        ))
        .routes(routes!(runbooks::export_runbook))
        .routes(routes!(runbooks::run_runbook))
        .routes(routes!(runbooks::get_runbook_result))
        .routes(routes!(runbooks::download_runbook_bundle))
        .merge(hitl::router())
        .merge(trajectory::router())
}

fn public_openapi_router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(health))
        .routes(routes!(telemetry::health_ready))
        .routes(routes!(auth::auth_status))
        .routes(routes!(auth::bootstrap))
        .routes(routes!(auth::login))
        .routes(routes!(auth::verify_totp))
        .routes(routes!(auth::accept_invite))
        .routes(routes!(auth::confirm_password_reset))
        .routes(routes!(auth::oidc_login))
        .routes(routes!(auth::oidc_callback))
        .routes(routes!(nodes::node_install_script))
        .routes(routes!(nodes::node_join))
        .routes(routes!(nodes::node_ws))
        .routes(routes!(node_updates::node_latest_release))
        .routes(routes!(node_updates::node_download_release))
        .routes(routes!(artifacts::node_download_pack_artifact))
        .routes(routes!(artifacts::node_start_upload))
        .routes(
            routes!(
                artifacts::node_patch_upload_chunk,
                artifacts::node_head_upload
            )
            .layer(DefaultBodyLimit::max(artifacts::MAX_CHUNK_BODY_BYTES)),
        )
        .routes(routes!(artifacts::node_sign_upload_parts))
        .routes(routes!(artifacts::node_complete_upload))
        .routes(routes!(artifacts::node_download_artifact))
}

/// Protected `/api/*` routes (without the outer `require_user` middleware).
///
/// Reused in-process by `POST /mcp` (`api::mcp::InProcessTransport`) after `/mcp` has already
/// authenticated the caller and attached [`crate::auth::CurrentUser`] to request extensions.
pub(crate) fn protected_routes(state: AppState) -> Router<AppState> {
    let (router, _) = protected_openapi_router().split_for_parts();
    // Inside require_user: only signed-in, successful actions count as activity.
    router.route_layer(from_fn_with_state(state, crate::lifecycle::track_activity))
}

pub fn router(state: AppState) -> Router<AppState> {
    let protected = protected_routes(state.clone())
        .route_layer(from_fn_with_state(state, crate::auth::require_user));
    let (public, _) = public_openapi_router().split_for_parts();

    Router::new()
        .merge(protected)
        .merge(public)
        .fallback(not_found)
        .layer(axum::middleware::from_fn(run_to_completion))
        .layer(DefaultBodyLimit::max(DEFAULT_API_BODY_LIMIT_BYTES))
}

/// Mutation cancel-safety middleware: a request that changes state runs to completion even if the client
/// goes away. Axum drops a handler's future when its connection closes (a browser tab
/// closed, a proxy timing out on a slow request); a handler dropped halfway could leave
/// half its work done (a job row with no job, an action without its audit entry). So
/// mutating requests run in a task of their own: dropping the response's future doesn't
/// cancel a task. Reads (GET, HEAD, OPTIONS: also event streams and console upgrades)
/// keep the default and stop with their client.
async fn run_to_completion(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::Method;
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(req).await;
    }
    match tokio::spawn(next.run(req)).await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::error!(error = %e, "request handler panicked");
            crate::error::AppError::from(lab_core::LabError::Other(e.to_string().into()))
                .into_response()
        }
    }
}

/// Minimal unauthenticated liveness check (omits `version` and `instance_id` to avoid leaking
/// host metadata on internet-facing deployments).
#[utoipa::path(get, path = "/health", tag = "host", responses((status = 200, body = Health)))]
pub async fn health() -> ApiJson<Health> {
    ApiJson(Health {
        status: "ok".into(),
        version: None,
        instance_id: None,
    })
}

/// Return the machine-readable OpenAPI 3.1 document for all `/api/*` endpoints.
#[utoipa::path(get, path = "/openapi.json", tag = "host", responses((status = 200, description = "OpenAPI 3.1 JSON document")))]
async fn openapi_json() -> impl IntoResponse {
    axum::Json(ApiDoc::openapi())
}

async fn not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        axum::Json(ApiError {
            code: "not_found".into(),
            message: "There's no such API endpoint".into(),
            hint: Some("See /api/openapi.json for the list of endpoints.".into()),
            field: None,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn every_openapi_operation_has_description_and_valid_tag() {
        let doc = serde_json::to_value(ApiDoc::openapi()).expect("serialize OpenAPI doc");
        let declared_tags: std::collections::HashSet<&str> = doc["tags"]
            .as_array()
            .expect("tags array")
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        let paths = doc["paths"].as_object().expect("paths object");
        assert!(
            paths.len() >= 100,
            "expected comprehensive OpenAPI paths, got {}",
            paths.len()
        );

        let mut missing_desc = Vec::new();
        let mut unknown_tags = Vec::new();
        for (path, item) in paths {
            for method in ["get", "post", "put", "patch", "delete", "head", "options"] {
                let Some(op) = item.get(method) else {
                    continue;
                };
                let summary = op
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let desc = op
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if summary.is_empty() && desc.is_empty() {
                    missing_desc.push(format!("{} {path}", method.to_uppercase()));
                }
                for tag in op
                    .get("tags")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if !declared_tags.contains(tag) {
                        unknown_tags.push(format!("{} {path} -> {tag}", method.to_uppercase()));
                    }
                }
            }
        }
        assert!(
            missing_desc.is_empty(),
            "OpenAPI operations missing summary/description: {missing_desc:?}"
        );
        assert!(
            unknown_tags.is_empty(),
            "OpenAPI operations using undeclared tags: {unknown_tags:?}"
        );

        // Verify HEAD upload status probes and OIDC redirect status codes are accurate.
        assert!(paths["/api/images/uploads/{id}"].get("head").is_some());
        assert!(paths["/api/packs/uploads/{id}"].get("head").is_some());
        assert!(paths["/api/openapi.json"].get("get").is_some());
        assert!(
            paths["/api/auth/oidc/login"]["get"]["responses"]
                .get("307")
                .is_some()
        );
        assert!(
            paths["/api/auth/oidc/callback"]["get"]["responses"]
                .get("303")
                .is_some()
        );
    }
}
