//! The `/api` router and its OpenAPI document.

use axum::Router;
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use lab_core::{ApiError, Health};
use utoipa::OpenApi;

use crate::error::ApiJson;
use crate::state::AppState;

pub mod agent;
pub mod archive;
pub mod console;
pub mod events;
pub mod guest;
pub mod host;
pub mod images;
pub mod jobs;
pub mod lifecycle;
pub mod machines;
pub mod mcp;
pub mod network;
pub mod nodes;
pub mod recordings;
pub mod settings;
pub mod snapshots;
pub mod team;
pub mod tokens;
pub mod tour;
pub mod users;

/// Default body size cap for `/api/*` requests (1 MiB).
const DEFAULT_API_BODY_LIMIT_BYTES: usize = 1024 * 1024;
/// Explicit body size cap for agent installer uploads (100 MiB, matching Cloudflare Free limit).
const INSTALLER_BODY_LIMIT_BYTES: usize = 100 * 1024 * 1024;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Testlab API",
        description = "labd JSON API. Requests authenticate via Cloudflare Access JWT (human browser) \
                       or scoped Bearer API tokens (CLI and remote MCP). \
                       Every non-2xx response body is an ApiError.",
    ),
    paths(
        health,
        users::me,
        tour::get_tour,
        tour::put_tour,
        tokens::list_tokens,
        tokens::create_token,
        tokens::revoke_token,
        users::list_users,
        users::update_user,
        users::list_audit,
        users::list_machine_audit,
        team::get_team_settings,
        team::update_team_settings,
        host::capacity,
        host::update_host,
        nodes::list_nodes,
        lifecycle::get_lifecycle,
        lifecycle::update_lifecycle,
        lifecycle::set_expiry,
        lifecycle::set_keep_running,
        settings::get_setting,
        settings::put_setting,
        machines::list_machines,
        machines::get_machine,
        machines::create_machine,
        machines::create_machines,
        network::options,
        network::set_network,
        machines::update_machine,
        machines::start_machine,
        machines::stop_machine,
        machines::hibernate_machine,
        machines::reboot_machine,
        machines::resize_machine,
        machines::clone_machine,
        machines::delete_machine,
        archive::archive_machine,
        archive::restore_machine,
        archive::backup_image,
        archive::list_backups,
        archive::restore_image,
        console::open_console,
        console::console_ws,
        recordings::list_recordings,
        recordings::stream_recording,
        recordings::delete_recording,
        guest::exec_command,
        guest::screenshot,
        guest::push_file,
        guest::pull_file,
        guest::unlock,
        guest::send_keys,
        guest::mouse,
        guest::wait_guest,
        guest::ui_tree,
        guest::clipboard,
        snapshots::list_snapshots,
        snapshots::create_snapshot,
        snapshots::revert_snapshot,
        snapshots::delete_snapshot,
        jobs::list_jobs,
        jobs::list_machine_jobs,
        jobs::get_job,
        jobs::job_log,
        jobs::cancel_job,
        events::events,
        images::catalog,
        images::list_images,
        images::download_image,
        images::register_image,
        images::build_image,
        images::delete_image,
        images::update_image,
        images::make_image,
        images::build_log,
        images::machine_login,
        agent::list_profiles,
        agent::get_profile,
        agent::create_profile,
        agent::update_profile,
        agent::delete_profile,
        agent::reveal_code,
        agent::upload_installer,
        agent::download_installer,
        agent::machine_agent,
        agent::install_agent,
        agent::uninstall_agent,
        agent::check_agent,
        agent::collect_logs,
        agent::download_logs,
        agent::guided_step,
        agent::guided_complete,
    ),
    components(schemas(
        lab_core::ApiError,
        lab_core::User,
        lab_core::TourState,
        lab_core::SetTourRequest,
        lab_core::TeamSettings,
        lab_core::UpdateTeamSettingsRequest,
        lab_core::Role,
        lab_core::Quota,
        lab_core::Machine,
        lab_core::MachineState,
        lab_core::MachineStats,
        lab_core::OsFamily,
        lab_core::ProviderKind,
        lab_core::Resources,
        lab_core::SizePreset,
        lab_core::Snapshot,
        lab_core::Job,
        lab_core::JobsPage,
        lab_core::JobKind,
        lab_core::JobState,
        lab_core::HostCapacity,
        lab_core::NodeStatus,
        lab_core::NodeCapacity,
        lab_core::NodeInfo,
        lab_core::StorageLocation,
        lab_core::StorageKind,
        lab_core::MachineArchive,
        lab_core::RestoreMachineRequest,
        lab_core::ImageBackup,
        lab_core::RestoreImageRequest,
        lab_core::Event,
        lab_core::AuditEntry,
        lab_core::AuditPage,
        lab_core::PageQuery,
        lab_core::Health,
        lab_core::TokenScope,
        lab_core::ApiToken,
        lab_core::CreateTokenRequest,
        lab_core::CreateTokenResponse,
        lab_core::CreateMachineRequest,
        lab_core::CreateMachineResponse,
        lab_core::CreateMachinesRequest,
        lab_core::CreateMachinesResponse,
        lab_core::NetworkMode,
        lab_core::NetworkCondition,
        lab_core::NetShaping,
        lab_core::NetPreset,
        lab_core::NetLimits,
        lab_core::NetAvailability,
        lab_core::NetworkOptions,
        lab_core::StopRequest,
        lab_core::DeleteMachineRequest,
        lab_core::UpdateMachineRequest,
        lab_core::ResizeMachineRequest,
        lab_core::CloneMachineRequest,
        lab_core::CreateSnapshotRequest,
        lab_core::UpdateUserRequest,
        lab_core::ConsoleProtocol,
        lab_core::ActiveConsoleSession,
        lab_core::ConsoleRecording,
        lab_core::OpenConsoleRequest,
        lab_core::OpenConsoleResponse,
        lab_core::ExecShell,
        lab_core::ExecShellOption,
        lab_core::GuestExecRequest,
        lab_core::GuestExecResponse,
        lab_core::WaitGuestRequest,
        lab_core::WaitGuestResponse,
        lab_core::GuestPushFileRequest,
        lab_core::GuestPullFileRequest,
        lab_core::GuestPullFileResponse,
        lab_core::UnlockGuestResponse,
        lab_core::SendKeysRequest,
        lab_core::SendKeysResponse,
        lab_core::MouseAction,
        lab_core::MouseRequest,
        lab_core::MouseResponse,
        lab_core::UiTreeRequest,
        lab_core::UiWindow,
        lab_core::UiElement,
        lab_core::UiTreeResponse,
        lab_core::ClipboardAction,
        lab_core::ClipboardRequest,
        lab_core::ClipboardResponse,
        lab_core::CatalogResponse,
        lab_core::CatalogOs,
        lab_core::CatalogPreset,
        lab_core::CatalogMedia,
        lab_core::ImageSetup,
        lab_core::Image,
        lab_core::ImageKind,
        lab_core::ImageState,
        lab_core::DownloadImageRequest,
        lab_core::RegisterImageRequest,
        lab_core::BuildImageRequest,
        lab_core::CustomImageInfo,
        lab_core::MakeImageRequest,
        lab_core::MakeImageResponse,
        lab_core::UpdateImageRequest,
        lab_core::MachineLogin,
        lab_core::UpdateHostRequest,
        lab_core::IdleAction,
        lab_core::LifecycleSettings,
        lab_core::UpdateLifecycleRequest,
        lab_core::SetExpiryRequest,
        lab_core::KeepRunningRequest,
        lab_core::Setting,
        lab_core::PutSettingRequest,
        lab_core::JobLogLine,
        lab_core::AgentMethod,
        lab_core::AgentState,
        lab_core::InstallerFile,
        lab_core::InstallerSource,
        lab_core::AgentOsMethod,
        lab_core::AgentOsMethods,
        lab_core::AgentProfile,
        lab_core::AgentOsMethodInput,
        lab_core::CreateAgentProfileRequest,
        lab_core::UpdateAgentProfileRequest,
        lab_core::RevealCodeResponse,
        lab_core::InstallAgentRequest,
        lab_core::GuidedStepRequest,
        lab_core::GuidedCompleteRequest,
        lab_core::GuidedStep,
        lab_core::AgentLogsInfo,
        lab_core::MachineAgent,
    )),
    tags(
        (name = "me", description = "The signed-in user"),
        (name = "tokens", description = "Scoped Bearer API tokens (human sessions only)"),
        (name = "machines", description = "Test machines"),
        (name = "snapshots", description = "Machine snapshots"),
        (name = "jobs", description = "Long-running operations"),
        (name = "admin", description = "Users, team defaults and the audit log (admins)"),
        (name = "host", description = "Host capacity, the RAM reserve, expiry and idle stop"),
        (name = "settings", description = "Org settings such as admin-written help text"),
        (name = "events", description = "Live updates (Server-Sent Events)"),
        (name = "images", description = "OS catalog and image library"),
        (name = "agent", description = "ControlUp agent profiles and per-machine agent"),
    )
)]
pub struct ApiDoc;

/// Protected `/api/*` routes (without the outer `require_user` middleware).
///
/// Reused in-process by `POST /mcp` (`api::mcp::InProcessTransport`) after `/mcp` has already
/// authenticated the caller and attached [`crate::auth::CurrentUser`] to request extensions.
pub(crate) fn protected_routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/me", get(users::me))
        .route("/me/tour", get(tour::get_tour).put(tour::put_tour))
        .route(
            "/tokens",
            get(tokens::list_tokens).post(tokens::create_token),
        )
        .route("/tokens/{id}", axum::routing::delete(tokens::revoke_token))
        .route("/openapi.json", get(openapi_json))
        .route("/users", get(users::list_users))
        .route("/users/{id}", axum::routing::patch(users::update_user))
        .route("/audit", get(users::list_audit))
        .route(
            "/team/settings",
            get(team::get_team_settings).patch(team::update_team_settings),
        )
        .route("/host", axum::routing::patch(host::update_host))
        .route("/host/capacity", get(host::capacity))
        .route("/nodes", get(nodes::list_nodes))
        .route(
            "/host/lifecycle",
            get(lifecycle::get_lifecycle).patch(lifecycle::update_lifecycle),
        )
        .route(
            "/settings/{key}",
            get(settings::get_setting).put(settings::put_setting),
        )
        .route(
            "/machines",
            get(machines::list_machines).post(machines::create_machine),
        )
        .route(
            "/machines/{id}",
            get(machines::get_machine)
                .patch(machines::update_machine)
                .delete(machines::delete_machine),
        )
        .route("/machines/batch", post(machines::create_machines))
        .route("/network-conditions", get(network::options))
        .route(
            "/machines/{id}/network",
            axum::routing::put(network::set_network),
        )
        .route("/machines/{id}/start", post(machines::start_machine))
        .route("/machines/{id}/stop", post(machines::stop_machine))
        .route(
            "/machines/{id}/hibernate",
            post(machines::hibernate_machine),
        )
        .route("/machines/{id}/reboot", post(machines::reboot_machine))
        .route("/machines/{id}/resize", post(machines::resize_machine))
        .route("/machines/{id}/clone", post(machines::clone_machine))
        .route(
            "/machines/{id}/expiry",
            axum::routing::put(lifecycle::set_expiry),
        )
        .route(
            "/machines/{id}/keep-running",
            axum::routing::put(lifecycle::set_keep_running),
        )
        .route("/machines/{id}/archive", post(archive::archive_machine))
        .route("/machines/{id}/restore", post(archive::restore_machine))
        .route("/machines/{id}/console", post(console::open_console))
        .route("/console/ws", get(console::console_ws))
        .route(
            "/machines/{id}/recordings",
            get(recordings::list_recordings),
        )
        .route("/recordings/{id}/stream", get(recordings::stream_recording))
        .route(
            "/recordings/{id}",
            axum::routing::delete(recordings::delete_recording),
        )
        .route("/machines/{id}/exec", post(guest::exec_command))
        .route("/machines/{id}/screenshot", get(guest::screenshot))
        .route(
            "/machines/{id}/files/push",
            post(guest::push_file).layer(axum::extract::DefaultBodyLimit::max(
                guest::PUSH_BODY_LIMIT_BYTES,
            )),
        )
        .route("/machines/{id}/files/pull", post(guest::pull_file))
        .route("/machines/{id}/unlock", post(guest::unlock))
        .route("/machines/{id}/keys", post(guest::send_keys))
        .route("/machines/{id}/mouse", post(guest::mouse))
        .route("/machines/{id}/wait-guest", post(guest::wait_guest))
        .route("/machines/{id}/ui-tree", post(guest::ui_tree))
        .route("/machines/{id}/clipboard", post(guest::clipboard))
        .route(
            "/machines/{id}/snapshots",
            get(snapshots::list_snapshots).post(snapshots::create_snapshot),
        )
        .route(
            "/machines/{id}/snapshots/{name}",
            axum::routing::delete(snapshots::delete_snapshot),
        )
        .route(
            "/machines/{id}/snapshots/{name}/revert",
            post(snapshots::revert_snapshot),
        )
        .route("/machines/{id}/jobs", get(jobs::list_machine_jobs))
        .route("/machines/{id}/audit", get(users::list_machine_audit))
        .route("/jobs", get(jobs::list_jobs))
        .route("/jobs/{id}", get(jobs::get_job))
        .route("/jobs/{id}/log", get(jobs::job_log))
        .route("/jobs/{id}/cancel", post(jobs::cancel_job))
        .route("/events", get(events::events))
        .route("/catalog", get(images::catalog))
        .route("/images", get(images::list_images))
        .route("/images/download", post(images::download_image))
        .route("/images/register", post(images::register_image))
        .route("/images/build", post(images::build_image))
        .route("/images/backups", get(archive::list_backups))
        .route("/images/restore", post(archive::restore_image))
        .route("/images/{id}/backup", post(archive::backup_image))
        .route(
            "/images/{id}",
            axum::routing::delete(images::delete_image).patch(images::update_image),
        )
        .route("/machines/{id}/make-image", post(images::make_image))
        .route("/images/logs/{job_id}", get(images::build_log))
        .route("/machines/{id}/login", get(images::machine_login))
        .route(
            "/agent-profiles",
            get(agent::list_profiles).post(agent::create_profile),
        )
        .route(
            "/agent-profiles/{id}",
            get(agent::get_profile)
                .patch(agent::update_profile)
                .delete(agent::delete_profile),
        )
        .route("/agent-profiles/{id}/reveal-code", post(agent::reveal_code))
        .route(
            "/agent-profiles/{id}/installers/{os}",
            axum::routing::put(agent::upload_installer).layer(
                axum::extract::DefaultBodyLimit::max(INSTALLER_BODY_LIMIT_BYTES),
            ),
        )
        .route(
            "/agent-profiles/{id}/installers/{os}/download",
            post(agent::download_installer),
        )
        .route("/machines/{id}/agent", get(agent::machine_agent))
        .route("/machines/{id}/agent/install", post(agent::install_agent))
        .route(
            "/machines/{id}/agent/uninstall",
            post(agent::uninstall_agent),
        )
        .route("/machines/{id}/agent/check", post(agent::check_agent))
        .route("/machines/{id}/agent/logs", post(agent::collect_logs))
        .route(
            "/machines/{id}/agent/logs/{job_id}",
            get(agent::download_logs),
        )
        .route("/machines/{id}/agent/guided-step", post(agent::guided_step))
        .route(
            "/machines/{id}/agent/guided-complete",
            post(agent::guided_complete),
        )
        // Inside require_user: only signed-in, successful actions count as activity.
        .route_layer(from_fn_with_state(state, crate::lifecycle::track_activity))
        .layer(axum::middleware::from_fn(run_to_completion))
        .layer(axum::extract::DefaultBodyLimit::max(
            DEFAULT_API_BODY_LIMIT_BYTES,
        ))
}

pub fn router(state: AppState) -> Router<AppState> {
    let protected = protected_routes(state.clone())
        .route_layer(from_fn_with_state(state, crate::auth::require_user));

    Router::new()
        .merge(protected)
        .route("/health", get(health))
        .route("/node/ws", get(nodes::node_ws))
        .fallback(not_found)
        .layer(axum::middleware::from_fn(run_to_completion))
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
#[utoipa::path(get, path = "/api/health", tag = "host", responses((status = 200, body = Health)))]
pub async fn health() -> ApiJson<Health> {
    ApiJson(Health {
        status: "ok".into(),
        version: None,
        instance_id: None,
    })
}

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
