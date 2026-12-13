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

pub mod archive;
pub mod artifacts;
pub mod auth;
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
pub mod tokens;
pub mod tour;
pub mod trajectory;
pub mod users;
pub mod webhooks;

/// Default body size cap for `/api/*` requests (1 MiB).
const DEFAULT_API_BODY_LIMIT_BYTES: usize = 1024 * 1024;
/// Direct `PUT` body size cap for pack/profile artifact uploads (64 MiB).
const PACK_ARTIFACT_DIRECT_BODY_LIMIT_BYTES: usize =
    crate::packs::artifacts::MAX_DIRECT_UPLOAD_BYTES;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Testlab API",
        description = "labd JSON API. Human browser sessions authenticate via local accounts \
                       (with optional TOTP 2FA), OIDC, or optional Cloudflare Access JWTs; \
                       CLI (`labctl`) and remote MCP (`/mcp`) clients authenticate via scoped \
                       Bearer API tokens. Every non-2xx response body is an ApiError.",
    ),
    paths(
        health,
        telemetry::health_ready,
        telemetry::system_health,
        telemetry::prometheus_metrics,
        openapi_json,
        auth::auth_status,
        auth::bootstrap,
        auth::login,
        auth::verify_totp,
        auth::accept_invite,
        auth::confirm_password_reset,
        auth::oidc_login,
        auth::oidc_callback,
        auth::logout,
        auth::list_sessions,
        auth::revoke_session,
        auth::me_security,
        auth::change_password,
        auth::totp_setup,
        auth::totp_confirm,
        auth::totp_disable,
        auth::list_invites,
        auth::create_invite,
        auth::revoke_invite,
        auth::set_user_disabled,
        auth::enable_user,
        auth::admin_reset_totp,
        auth::admin_reset_password,
        users::me,
        tour::get_tour,
        tour::put_tour,
        tokens::list_tokens,
        tokens::create_token,
        tokens::revoke_token,
        users::list_users,
        users::user_directory,
        users::update_user,
        users::list_audit,
        users::list_machine_audit,
        groups::list_groups,
        groups::create_group,
        groups::get_group,
        groups::update_group,
        groups::delete_group,
        groups::list_group_members,
        groups::add_group_member,
        groups::update_group_member,
        groups::remove_group_member,
        team::get_team_settings,
        team::update_team_settings,
        host::capacity,
        host::update_host,
        nodes::list_nodes,
        nodes::get_node,
        nodes::update_node,
        nodes::delete_node,
        nodes::revoke_node,
        nodes::drain_node_vms,
        nodes::warm_node_cache,
        node_updates::get_node_update_policy,
        node_updates::update_node_update_policy,
        node_updates::trigger_node_update,
        node_updates::start_node_rollout,
        node_updates::pause_node_rollout,
        node_updates::resume_node_rollout,
        node_updates::cancel_node_rollout,
        node_updates::list_node_releases,
        node_updates::upload_node_release,
        node_updates::delete_node_release,
        node_updates::node_latest_release,
        node_updates::node_download_release,
        telemetry::node_metrics,
        node_ops::node_doctor,
        node_ops::evict_node_cache,
        nodes::create_join_token,
        nodes::list_join_tokens,
        nodes::delete_join_token,
        nodes::node_install_script,
        nodes::node_join,
        nodes::node_ws,
        artifacts::node_download_artifact,
        artifacts::node_download_pack_artifact,
        artifacts::node_start_upload,
        artifacts::node_sign_upload_parts,
        artifacts::node_patch_upload_chunk,
        artifacts::node_head_upload,
        artifacts::node_complete_upload,
        lifecycle::get_lifecycle,
        lifecycle::update_lifecycle,
        retention::get_retention,
        retention::update_retention,
        retention::run_retention,
        webhooks::list_webhooks,
        webhooks::create_webhook,
        webhooks::get_webhook,
        webhooks::update_webhook,
        webhooks::delete_webhook,
        webhooks::test_webhook,
        webhooks::list_webhook_deliveries,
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
        machines::transfer_machine,
        node_ops::move_machine,
        telemetry::machine_metrics,
        machines::list_media,
        machines::attach_media,
        machines::eject_media,
        machines::delete_machine,
        archive::archive_machine,
        archive::restore_machine,
        archive::backup_image,
        archive::list_backups,
        archive::restore_image,
        console::open_console,
        console::open_build_console,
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
        guest::release_inputs,
        guest::wait_guest,
        guest::ui_tree,
        guest::focus_window,
        guest::act,
        guest::wait_for,
        guest::clipboard,
        hitl::type_secret,
        hitl::request_human,
        hitl::list_approvals,
        hitl::get_approval,
        hitl::takeover,
        hitl::resume,
        hitl::verify_runbook,
        trajectory::start_headless_recording,
        trajectory::stop_headless_recording,
        trajectory::recording_trajectory,
        trajectory::machine_trajectory,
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
        artifacts::start_iso_upload,
        artifacts::sign_iso_upload_parts,
        artifacts::patch_iso_upload_chunk,
        artifacts::head_iso_upload,
        artifacts::complete_iso_upload,
        artifacts::start_pack_upload,
        artifacts::sign_pack_upload_parts,
        artifacts::patch_pack_upload_chunk,
        artifacts::head_pack_upload,
        artifacts::complete_pack_upload,
        packs::list_packs,
        packs::get_pack,
        packs::create_pack,
        packs::update_pack,
        packs::delete_pack,
        packs::import_pack,
        packs::export_pack,
        packs::sync_packs,
        packs::upload_pack_artifact,
        packs::download_pack_artifact,
        packs::list_profiles,
        packs::get_profile,
        packs::create_profile,
        packs::update_profile,
        packs::delete_profile,
        packs::reveal_secret,
        packs::upload_profile_artifact,
        packs::download_profile_artifact,
        packs::list_machine_packs,
        packs::install_pack,
        packs::uninstall_pack,
        packs::check_pack,
        packs::collect_pack_logs,
        packs::download_pack_logs,
        packs::guided_step,
        packs::guided_complete,
        packs::run_pack_action,
        runbooks::list_runbooks,
        runbooks::get_runbook,
        runbooks::create_runbook,
        runbooks::update_runbook,
        runbooks::delete_runbook,
        runbooks::import_runbook,
        runbooks::export_runbook,
        runbooks::run_runbook,
        runbooks::get_runbook_result,
        runbooks::download_runbook_bundle,
    ),
    components(schemas(
        lab_core::ApiError,
        lab_core::InvitePurpose,
        lab_core::AuthStatusResponse,
        lab_core::BootstrapRequest,
        lab_core::LoginRequest,
        lab_core::LoginResponse,
        lab_core::TotpVerifyRequest,
        lab_core::TotpSetupResponse,
        lab_core::TotpConfirmRequest,
        lab_core::TotpConfirmResponse,
        lab_core::TotpDisableRequest,
        lab_core::ChangePasswordRequest,
        lab_core::CreateInviteRequest,
        lab_core::UserInvite,
        lab_core::CreateInviteResponse,
        lab_core::AcceptInviteRequest,
        lab_core::ResetPasswordRequest,
        lab_core::SetUserDisabledRequest,
        lab_core::AuthSessionInfo,
        lab_core::UserSecurityStatus,
        lab_core::User,
        lab_core::TourState,
        lab_core::SetTourRequest,
        lab_core::TeamSettings,
        lab_core::UpdateTeamSettingsRequest,
        lab_core::Role,
        lab_core::Quota,
        lab_core::GroupRole,
        lab_core::GroupMembershipSummary,
        lab_core::GroupQuota,
        lab_core::Group,
        lab_core::GroupMember,
        lab_core::CreateGroupRequest,
        lab_core::UpdateGroupRequest,
        lab_core::AddGroupMemberRequest,
        lab_core::UpdateGroupMemberRequest,
        lab_core::UserSummary,
        lab_core::Machine,
        lab_core::MachineVisibility,
        lab_core::MachineShareAccess,
        lab_core::MachineShare,
        lab_core::MachineShareInput,
        lab_core::TransferMachineRequest,
        lab_core::MachineState,
        lab_core::MachineStats,
        lab_core::MachineMetricsPoint,
        lab_core::MachineMetricsHistory,
        lab_core::MoveMachineRequest,
        lab_core::OsFamily,
        lab_core::ProviderKind,
        lab_core::Resources,
        lab_core::DiskBus,
        lab_core::MachineHardwareConfig,
        lab_core::AttachedMedia,
        lab_core::SizePreset,
        lab_core::Snapshot,
        lab_core::Job,
        lab_core::JobsPage,
        lab_core::JobKind,
        lab_core::JobState,
        lab_core::HostCapacity,
        lab_core::NodeStatus,
        lab_core::NodeCapabilities,
        lab_core::NodeCapacity,
        lab_core::NodeTransportStats,
        lab_core::NodeMetricsPoint,
        lab_core::NodeMetricsHistory,
        lab_core::DoctorCheckStatus,
        lab_core::DoctorCheck,
        lab_core::NodeDoctorResponse,
        lab_core::EvictCacheRequest,
        lab_core::EvictCacheResponse,
        lab_core::NodeInfo,
        lab_core::NodeVersionStatus,
        lab_core::NodeUpdateState,
        lab_core::NodeUpdateDrainMode,
        lab_core::NodeUpdatePolicyMode,
        lab_core::NodeUpdateOverride,
        lab_core::NodeUpdateMaintenanceWindow,
        lab_core::NodeUpdatePolicy,
        lab_core::UpdateNodeUpdatePolicyRequest,
        lab_core::NodeRolloutState,
        lab_core::NodeRolloutTrigger,
        lab_core::NodeUpdateTrigger,
        lab_core::NodeRolloutStatus,
        lab_core::NodeUpdateRecord,
        lab_core::NodeReleaseAsset,
        node_updates::LatestReleaseResponse,
        lab_core::NodeUpdateOverview,
        lab_core::TriggerNodeUpdateRequest,
        lab_core::StartNodeRolloutRequest,
        lab_core::NodeJoinRequest,
        lab_core::NodeJoinResponse,
        lab_core::CreateJoinTokenRequest,
        lab_core::NodeJoinTokenInfo,
        lab_core::CreateJoinTokenResponse,
        lab_core::UpdateNodeRequest,
        lab_core::WarmCacheRequest,
        lab_core::WarmCacheResponse,
        lab_core::DrainNodeVmsAction,
        lab_core::DrainNodeVmsRequest,
        lab_core::DrainNodeVmsResponse,
        lab_core::UploadMode,
        lab_core::UploadPurpose,
        lab_core::StartUploadRequest,
        lab_core::StartUploadResponse,
        lab_core::SignPartsRequest,
        lab_core::SignedPartUrl,
        lab_core::SignPartsResponse,
        lab_core::CompletedPart,
        lab_core::CompleteUploadRequest,
        lab_core::StorageLocation,
        lab_core::StorageKind,
        lab_core::StorageBackendKind,
        lab_core::MachineArchive,
        lab_core::RestoreMachineRequest,
        lab_core::ImageBackup,
        lab_core::RestoreImageRequest,
        lab_core::Event,
        lab_core::AuditEntry,
        lab_core::AuditPage,
        lab_core::PageQuery,
        lab_core::Health,
        lab_core::ComponentStatus,
        lab_core::ComponentHealth,
        lab_core::SystemHealthReport,
        lab_core::RetentionSettings,
        lab_core::UpdateRetentionRequest,
        crate::lifecycle::retention::RetentionReport,
        lab_core::WebhookEventKind,
        lab_core::WebhookFormat,
        lab_core::WebhookEndpoint,
        lab_core::CreateWebhookRequest,
        lab_core::UpdateWebhookRequest,
        lab_core::WebhookDelivery,
        lab_core::WebhookTestResponse,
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
        lab_core::NodeNetworkOptions,
        lab_core::NetworkOptions,
        lab_core::StopRequest,
        lab_core::DeleteMachineRequest,
        lab_core::UpdateMachineRequest,
        lab_core::ResizeMachineRequest,
        lab_core::CloneMachineRequest,
        lab_core::AttachMediaRequest,
        lab_core::EjectMediaRequest,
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
        lab_core::KeyAction,
        lab_core::UnicodeMode,
        lab_core::DisplayGeometry,
        lab_core::CropRegion,
        lab_core::ScreenshotFormat,
        lab_core::ScreenshotMeta,
        lab_core::SendKeysRequest,
        lab_core::SendKeysResponse,
        lab_core::MouseAction,
        lab_core::MouseButton,
        lab_core::MouseRequest,
        lab_core::MouseResponse,
        lab_core::UiTreeFormat,
        lab_core::UiTreeRequest,
        lab_core::UiWindow,
        lab_core::UiElement,
        lab_core::UiTreeResponse,
        lab_core::FocusWindowRequest,
        crate::services::guest::FocusWindowResponse,
        lab_core::SettleOptions,
        lab_core::SettleReport,
        lab_core::GuestActStep,
        lab_core::GuestActRequest,
        lab_core::GuestActResponse,
        lab_core::GuestWaitCondition,
        lab_core::GuestWaitForRequest,
        lab_core::GuestWaitForResponse,
        lab_core::ClipboardAction,
        lab_core::ClipboardRequest,
        lab_core::ClipboardResponse,
        lab_core::GuestTypeSecretRequest,
        lab_core::HitlStatus,
        lab_core::HitlRequest,
        lab_core::HitlApproval,
        lab_core::TrajectoryEvent,
        crate::services::hitl::HitlResumeRequest,
        crate::services::hitl::HitlMachineState,
        crate::services::secret_input::TypeSecretResponse,
        crate::packs::verify::VerifyRunbookRequest,
        crate::packs::verify::VerifyRunbookResponse,
        crate::services::trajectory::StartHeadlessRecordingRequest,
        crate::services::trajectory::StartHeadlessRecordingResponse,
        crate::services::trajectory::StopHeadlessRecordingResponse,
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
        lab_core::CustomIsoInfo,
        lab_core::BaseImageBootMode,
        lab_core::MakeImageMode,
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
        lab_core::PackSource,
        lab_core::ResourceScope,
        lab_core::ResourceVisibility,
        lab_core::ParamKind,
        lab_core::PackMode,
        lab_core::PackShell,
        lab_core::ArtifactSource,
        lab_core::MagicCheck,
        lab_core::HealthState,
        lab_core::HealthCheckStatus,
        lab_core::HealthCheckItem,
        lab_core::StructuredHealthResult,
        lab_core::PackHealthPolicy,
        lab_core::ParamDef,
        lab_core::InstallOptionDef,
        lab_core::PackArtifactSpec,
        lab_core::PackHookSpec,
        lab_core::OsHookSpecs,
        lab_core::PackActionDef,
        lab_core::GuidedSpec,
        lab_core::LogPathRule,
        lab_core::WindowsEventLogSpec,
        lab_core::JournaldLogSpec,
        lab_core::MacOsUnifiedLogSpec,
        lab_core::NativeLogCollector,
        lab_core::LogCollectorSpec,
        lab_core::OsPackSpec,
        lab_core::OsPackSpecs,
        lab_core::PackManifest,
        lab_core::RunbookManifest,
        lab_core::PackArtifactInfo,
        lab_core::SoftwarePack,
        lab_core::SoftwarePackSummary,
        lab_core::CreatePackRequest,
        lab_core::UpdatePackRequest,
        lab_core::PackOsOverride,
        lab_core::PackOsOverrides,
        lab_core::PackProfile,
        lab_core::CreatePackProfileRequest,
        lab_core::UpdatePackProfileRequest,
        lab_core::RevealPackSecretResponse,
        lab_core::PackLogsInfo,
        lab_core::PackGuidedStepState,
        lab_core::MachinePackSummary,
        lab_core::MachinePackDetail,
        lab_core::MachinePackInstallSpec,
        lab_core::InstallPackRequest,
        lab_core::RunPackActionRequest,
        lab_core::GuidedStepTickRequest,
        lab_core::GuidedPackCompleteRequest,
        lab_core::BakedPackInfo,
        lab_core::SnapshotPackState,
        lab_core::RunbookScript,
        lab_core::CreateRunbookRequest,
        lab_core::UpdateRunbookRequest,
        lab_core::RunRunbookRequest,
        lab_core::RunbookRunResult,
        lab_core::DownloadPackArtifactRequest,
        lab_core::ImportTomlRequest,
        lab_core::PackSyncResponse,
    )),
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
pub struct ApiDoc;

/// Protected `/api/*` routes (without the outer `require_user` middleware).
///
/// Reused in-process by `POST /mcp` (`api::mcp::InProcessTransport`) after `/mcp` has already
/// authenticated the caller and attached [`crate::auth::CurrentUser`] to request extensions.
pub(crate) fn protected_routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/me", get(users::me))
        .route("/me/tour", get(tour::get_tour).put(tour::put_tour))
        .route("/auth/logout", post(auth::logout))
        .route("/auth/sessions", get(auth::list_sessions))
        .route(
            "/auth/sessions/{id}",
            axum::routing::delete(auth::revoke_session),
        )
        .route("/auth/me/security", get(auth::me_security))
        .route("/auth/password", post(auth::change_password))
        .route("/auth/totp/setup", post(auth::totp_setup))
        .route("/auth/totp/confirm", post(auth::totp_confirm))
        .route("/auth/totp/disable", post(auth::totp_disable))
        .route(
            "/auth/invites",
            get(auth::list_invites).post(auth::create_invite),
        )
        .route(
            "/auth/invites/{id}",
            axum::routing::delete(auth::revoke_invite),
        )
        .route(
            "/tokens",
            get(tokens::list_tokens).post(tokens::create_token),
        )
        .route("/tokens/{id}", axum::routing::delete(tokens::revoke_token))
        .route("/openapi.json", get(openapi_json))
        .route("/users", get(users::list_users))
        .route("/users/directory", get(users::user_directory))
        .route("/users/{id}", axum::routing::patch(users::update_user))
        .route(
            "/groups",
            get(groups::list_groups).post(groups::create_group),
        )
        .route(
            "/groups/{id}",
            get(groups::get_group)
                .patch(groups::update_group)
                .delete(groups::delete_group),
        )
        .route(
            "/groups/{id}/members",
            get(groups::list_group_members).post(groups::add_group_member),
        )
        .route(
            "/groups/{id}/members/{user_id}",
            axum::routing::patch(groups::update_group_member).delete(groups::remove_group_member),
        )
        .route("/users/{id}/disable", post(auth::set_user_disabled))
        .route("/users/{id}/enable", post(auth::enable_user))
        .route("/users/{id}/reset-totp", post(auth::admin_reset_totp))
        .route(
            "/users/{id}/reset-password",
            post(auth::admin_reset_password),
        )
        .route("/audit", get(users::list_audit))
        .route(
            "/team/settings",
            get(team::get_team_settings).patch(team::update_team_settings),
        )
        .route("/host", axum::routing::patch(host::update_host))
        .route("/host/capacity", get(host::capacity))
        .route(
            "/host/retention",
            get(retention::get_retention).patch(retention::update_retention),
        )
        .route("/host/retention/run", post(retention::run_retention))
        .route("/system/health", get(telemetry::system_health))
        .route(
            "/webhooks",
            get(webhooks::list_webhooks).post(webhooks::create_webhook),
        )
        .route(
            "/webhooks/{id}",
            get(webhooks::get_webhook)
                .patch(webhooks::update_webhook)
                .delete(webhooks::delete_webhook),
        )
        .route("/webhooks/{id}/test", post(webhooks::test_webhook))
        .route(
            "/webhooks/{id}/deliveries",
            get(webhooks::list_webhook_deliveries),
        )
        .route("/nodes", get(nodes::list_nodes))
        .route(
            "/nodes/update-policy",
            get(node_updates::get_node_update_policy)
                .patch(node_updates::update_node_update_policy),
        )
        .route(
            "/nodes/releases",
            get(node_updates::list_node_releases)
                .post(node_updates::upload_node_release)
                .layer(axum::extract::DefaultBodyLimit::max(
                    node_updates::MAX_RELEASE_MULTIPART_BODY_BYTES,
                )),
        )
        .route(
            "/nodes/releases/{version}/{target_triple}",
            axum::routing::delete(node_updates::delete_node_release),
        )
        .route(
            "/nodes/updates/rollout",
            post(node_updates::start_node_rollout),
        )
        .route(
            "/nodes/updates/rollout/pause",
            post(node_updates::pause_node_rollout),
        )
        .route(
            "/nodes/updates/rollout/resume",
            post(node_updates::resume_node_rollout),
        )
        .route(
            "/nodes/updates/rollout/cancel",
            post(node_updates::cancel_node_rollout),
        )
        .route(
            "/nodes/join-tokens",
            get(nodes::list_join_tokens).post(nodes::create_join_token),
        )
        .route(
            "/nodes/join-tokens/{id}",
            axum::routing::delete(nodes::delete_join_token),
        )
        .route(
            "/nodes/{id}",
            get(nodes::get_node)
                .patch(nodes::update_node)
                .delete(nodes::delete_node),
        )
        .route(
            "/nodes/{id}/update",
            post(node_updates::trigger_node_update),
        )
        .route("/nodes/{id}/revoke", post(nodes::revoke_node))
        .route("/nodes/{id}/drain-vms", post(nodes::drain_node_vms))
        .route("/nodes/{id}/cache/warm", post(nodes::warm_node_cache))
        .route("/nodes/{id}/cache/evict", post(node_ops::evict_node_cache))
        .route("/nodes/{id}/doctor", post(node_ops::node_doctor))
        .route("/nodes/{id}/metrics", get(telemetry::node_metrics))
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
        .route("/machines/{id}/transfer", post(machines::transfer_machine))
        .route("/machines/{id}/move", post(node_ops::move_machine))
        .route("/machines/{id}/metrics", get(telemetry::machine_metrics))
        .route(
            "/machines/{id}/media",
            get(machines::list_media).post(machines::attach_media),
        )
        .route("/machines/{id}/media/eject", post(machines::eject_media))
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
        .merge(guest::router())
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
        .route("/images/uploads", post(artifacts::start_iso_upload))
        .route(
            "/images/uploads/{id}",
            axum::routing::patch(artifacts::patch_iso_upload_chunk)
                .head(artifacts::head_iso_upload)
                .layer(axum::extract::DefaultBodyLimit::max(
                    artifacts::MAX_CHUNK_BODY_BYTES,
                )),
        )
        .route(
            "/images/uploads/{id}/parts",
            post(artifacts::sign_iso_upload_parts),
        )
        .route(
            "/images/uploads/{id}/complete",
            post(artifacts::complete_iso_upload),
        )
        .route("/images/backups", get(archive::list_backups))
        .route("/images/restore", post(archive::restore_image))
        .route("/images/{id}/backup", post(archive::backup_image))
        .route(
            "/images/{id}",
            axum::routing::delete(images::delete_image).patch(images::update_image),
        )
        .route("/machines/{id}/make-image", post(images::make_image))
        .route("/images/logs/{job_id}", get(images::build_log))
        .route(
            "/images/builds/{job_id}/console",
            post(console::open_build_console),
        )
        .route("/machines/{id}/login", get(images::machine_login))
        // Software Packs (§9.8)
        .route("/packs", get(packs::list_packs).post(packs::create_pack))
        .route("/packs/import", post(packs::import_pack))
        .route("/packs/sync", post(packs::sync_packs))
        .route("/packs/uploads", post(artifacts::start_pack_upload))
        .route(
            "/packs/uploads/{id}",
            axum::routing::patch(artifacts::patch_pack_upload_chunk)
                .head(artifacts::head_pack_upload)
                .layer(axum::extract::DefaultBodyLimit::max(
                    artifacts::MAX_CHUNK_BODY_BYTES,
                )),
        )
        .route(
            "/packs/uploads/{id}/parts",
            post(artifacts::sign_pack_upload_parts),
        )
        .route(
            "/packs/uploads/{id}/complete",
            post(artifacts::complete_pack_upload),
        )
        .route(
            "/packs/{id}",
            get(packs::get_pack)
                .patch(packs::update_pack)
                .delete(packs::delete_pack),
        )
        .route("/packs/{id}/export", get(packs::export_pack))
        .route(
            "/packs/{id}/artifacts/{os}",
            axum::routing::put(packs::upload_pack_artifact).layer(
                axum::extract::DefaultBodyLimit::max(PACK_ARTIFACT_DIRECT_BODY_LIMIT_BYTES),
            ),
        )
        .route(
            "/packs/{id}/artifacts/{os}/download",
            post(packs::download_pack_artifact),
        )
        // Pack Profiles (§9.8)
        .route(
            "/pack-profiles",
            get(packs::list_profiles).post(packs::create_profile),
        )
        .route(
            "/pack-profiles/{id}",
            get(packs::get_profile)
                .patch(packs::update_profile)
                .delete(packs::delete_profile),
        )
        .route(
            "/pack-profiles/{id}/secrets/{key}/reveal",
            post(packs::reveal_secret),
        )
        .route(
            "/pack-profiles/{id}/artifacts/{os}",
            axum::routing::put(packs::upload_profile_artifact).layer(
                axum::extract::DefaultBodyLimit::max(PACK_ARTIFACT_DIRECT_BODY_LIMIT_BYTES),
            ),
        )
        .route(
            "/pack-profiles/{id}/artifacts/{os}/download",
            post(packs::download_profile_artifact),
        )
        // Per-machine Software Packs (§9.8)
        .route("/machines/{id}/packs", get(packs::list_machine_packs))
        .route(
            "/machines/{id}/packs/{pack_id}/install",
            post(packs::install_pack),
        )
        .route(
            "/machines/{id}/packs/{pack_id}/uninstall",
            post(packs::uninstall_pack),
        )
        .route(
            "/machines/{id}/packs/{pack_id}/check",
            post(packs::check_pack),
        )
        .route(
            "/machines/{id}/packs/{pack_id}/logs",
            post(packs::collect_pack_logs),
        )
        .route(
            "/machines/{id}/packs/{pack_id}/logs/{job_id}",
            get(packs::download_pack_logs),
        )
        .route(
            "/machines/{id}/packs/{pack_id}/guided-step",
            post(packs::guided_step),
        )
        .route(
            "/machines/{id}/packs/{pack_id}/guided-complete",
            post(packs::guided_complete),
        )
        .route(
            "/machines/{id}/packs/{pack_id}/actions/{action_slug}",
            post(packs::run_pack_action),
        )
        // Standalone Runbook Scripts (§9.8)
        .route(
            "/runbooks",
            get(runbooks::list_runbooks).post(runbooks::create_runbook),
        )
        .route("/runbooks/import", post(runbooks::import_runbook))
        .route(
            "/runbooks/{id}",
            get(runbooks::get_runbook)
                .patch(runbooks::update_runbook)
                .delete(runbooks::delete_runbook),
        )
        .route("/runbooks/{id}/export", get(runbooks::export_runbook))
        .route(
            "/machines/{id}/runbooks/{slug}/run",
            post(runbooks::run_runbook),
        )
        .route(
            "/machines/{id}/runbooks/runs/{job_id}",
            get(runbooks::get_runbook_result),
        )
        .route(
            "/machines/{id}/runbooks/bundles/{job_id}",
            get(runbooks::download_runbook_bundle),
        )
        .merge(hitl::router())
        .merge(trajectory::router())
        // Inside require_user: only signed-in, successful actions count as activity.
        .route_layer(from_fn_with_state(state, crate::lifecycle::track_activity))
}

pub fn router(state: AppState) -> Router<AppState> {
    let protected = protected_routes(state.clone())
        .route_layer(from_fn_with_state(state, crate::auth::require_user));

    Router::new()
        .merge(protected)
        .route("/health", get(health))
        .route("/health/ready", get(telemetry::health_ready))
        .route("/auth/status", get(auth::auth_status))
        .route("/auth/bootstrap", post(auth::bootstrap))
        .route("/auth/login", post(auth::login))
        .route("/auth/totp/verify", post(auth::verify_totp))
        .route("/auth/invites/accept", post(auth::accept_invite))
        .route(
            "/auth/password-reset/confirm",
            post(auth::confirm_password_reset),
        )
        .route("/auth/oidc/login", get(auth::oidc_login))
        .route("/auth/oidc/callback", get(auth::oidc_callback))
        .route("/node/install-node.sh", get(nodes::node_install_script))
        .route("/node/join", post(nodes::node_join))
        .route("/node/ws", get(nodes::node_ws))
        .route(
            "/node/releases/latest",
            get(node_updates::node_latest_release),
        )
        .route(
            "/node/releases/{version}/{asset}",
            get(node_updates::node_download_release),
        )
        .route(
            "/node/artifacts/pack/{sha256}",
            get(artifacts::node_download_pack_artifact),
        )
        .route(
            "/node/artifacts/uploads",
            post(artifacts::node_start_upload),
        )
        .route(
            "/node/artifacts/uploads/{id}",
            axum::routing::patch(artifacts::node_patch_upload_chunk)
                .head(artifacts::node_head_upload)
                .layer(axum::extract::DefaultBodyLimit::max(
                    artifacts::MAX_CHUNK_BODY_BYTES,
                )),
        )
        .route(
            "/node/artifacts/uploads/{id}/parts",
            post(artifacts::node_sign_upload_parts),
        )
        .route(
            "/node/artifacts/uploads/{id}/complete",
            post(artifacts::node_complete_upload),
        )
        .route(
            "/node/artifacts/{sha256}",
            get(artifacts::node_download_artifact),
        )
        .fallback(not_found)
        .layer(axum::middleware::from_fn(run_to_completion))
        .layer(axum::extract::DefaultBodyLimit::max(
            DEFAULT_API_BODY_LIMIT_BYTES,
        ))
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

/// Return the machine-readable OpenAPI 3.1 document for all `/api/*` endpoints.
#[utoipa::path(get, path = "/api/openapi.json", tag = "host", responses((status = 200, description = "OpenAPI 3.1 JSON document")))]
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
