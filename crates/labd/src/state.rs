//! Shared application state handed to every handler.

use std::ops::Deref;
use std::sync::Arc;

use anyhow::Context as _;
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Maximum concurrent in-flight HTTP requests before shedding load with `503`.
pub const MAX_HTTP_IN_FLIGHT: usize = 256;
/// Maximum concurrent `/api/events` and `POST /mcp` SSE connections before returning `503`.
pub const MAX_SSE_STREAMS: usize = 32;
/// Maximum concurrent `/api/console/ws` Guacamole WebSocket tunnels before returning `503`.
pub const MAX_CONSOLE_WS: usize = 16;
/// Maximum concurrent `/api/node/ws` worker node WebSocket sessions before returning `503`.
pub const MAX_NODE_WS: usize = 256;
/// Maximum concurrent `/api/node/artifacts/*` artifact transfers before returning `503` (§8.2).
pub const MAX_NODE_ARTIFACTS: usize = 64;
/// Maximum concurrent admin/CLI resumable uploads (`/api/images/uploads/*`, `/api/packs/uploads/*`)
/// before returning `503` (§6.4).
pub const MAX_UPLOADS: usize = 32;

use crate::artifacts::{ArtifactStore, UploadManager, build_artifact_store};
use crate::auth::IdentityResolver;
use crate::auth_local::{LocalAuthState, SessionRevocationHub};
use crate::auth_oidc::OidcAuth;
use crate::capacity::HostProbe;
use crate::config::Config;
use crate::console::{ActiveConsoles, ConsoleTickets};
use crate::db::Db;
use crate::events::EventBus;
use crate::images::ImageCatalog;
use crate::jobs::JobManager;
use crate::providers::NodeRegistry;
use crate::ratelimit::RateLimiters;
use crate::secrets::SecretBox;
use crate::storage::{RealFs, Storage};
use crate::telemetry::TelemetryStore;
use crate::webhooks::WebhookDispatcher;

pub struct Inner {
    pub config: Config,
    pub db: Db,
    /// Active compute node registry (`node_id -> Arc<NodeHandle>`).
    pub nodes: Arc<NodeRegistry>,
    pub events: EventBus,
    pub jobs: JobManager,
    pub auth: Arc<dyn IdentityResolver>,
    pub probe: Arc<dyn HostProbe>,
    pub images: Arc<dyn ImageCatalog>,
    /// Seals/opens registration codes and guest passwords.
    pub secrets: Arc<SecretBox>,
    /// `notify_one()` to run a reconcile pass now.
    pub reconcile: Arc<Notify>,
    /// Serialises reconcile passes.
    pub reconcile_lock: tokio::sync::Mutex<()>,
    /// Serialises machine placement + admission under PostgreSQL MVCC (§5.1).
    pub scheduler_lock: tokio::sync::Mutex<()>,
    /// Cancelled on shutdown or leader-lock loss; ends SSE streams, console tunnels, and background tasks.
    pub shutdown: CancellationToken,
    /// Structured graceful drain tracker for background tasks (reconciler, lifecycle, leader keepalive, node WS).
    pub tracker: TaskTracker,
    /// Unredeemed console tokens (memory only).
    pub consoles: ConsoleTickets,
    /// Active browser console sessions per machine (memory only).
    pub active_consoles: ActiveConsoles,
    /// Per-machine `HITL` pause gates and out-of-band verifier Runbook input locks.
    pub hitl: crate::services::hitl::HitlManager,
    /// Active headless background `.guac` recorders and trajectory coordinator.
    pub trajectory: crate::services::trajectory::TrajectoryManager,
    /// Storage locations (data, library, archive): availability and free space.
    pub storage: Arc<Storage>,
    /// Unified central artifact store (`R2ArtifactStore` primary or `LocalFsArtifactStore` fallback, §6.1).
    pub artifacts: Arc<dyn ArtifactStore>,
    /// Scoped upload grant & pending resumable upload session coordinator (§6.4).
    pub uploads: Arc<UploadManager>,
    /// Expiry and idle auto-stop: settings, console sessions, clocks.
    pub lifecycle: crate::lifecycle::Lifecycle,
    /// Bounded in-memory telemetry history ring buffers for nodes and running machines.
    pub telemetry: Arc<TelemetryStore>,
    /// Bounded async outbound webhook dispatcher (Slack, Discord, signed generic JSON).
    pub webhooks: WebhookDispatcher,
    /// Network conditions: what was applied, one apply at a time per machine.
    pub net: crate::netcond::NetState,
    /// Per-machine USB Wi-Fi passthrough operation serialization.
    pub wifi: crate::wifi::WifiState,
    /// Per-machine monotonic accessibility-tree epoch store for `target_ref` resolution.
    pub ui_epochs: crate::services::guest::ui_tree::epoch::UiEpochStore,
    /// Bounded per-machine authoritative display geometry cache.
    pub display_geometry_cache: crate::services::guest::input::DisplayGeometryCache,
    /// In-memory rate limiters (auth failures, machine create, guest exec).
    pub ratelimit: Arc<RateLimiters>,
    /// Pre-parsed `trusted_proxies` CIDRs for rightmost-untrusted XFF / proxy header checks.
    pub trusted_proxies: Vec<ipnet::IpNet>,
    /// Broadcast registry terminating active SSE streams & console tunnels on session revocation.
    pub session_revocations: Arc<SessionRevocationHub>,
    /// Ephemeral local-auth state (one-time bootstrap token, pre-2FA challenges, pending TOTP).
    pub local_auth: Arc<LocalAuthState>,
    /// Optional Phase 5 OIDC + PKCE client manager (`[auth.oidc]`).
    pub oidc: Option<Arc<OidcAuth>>,
    /// Dedicated IP rate limiter for `POST /api/node/join` failures (`5 fails / 5 min`, §8.1).
    pub node_join_failures: crate::ratelimit::RateLimiter,
    /// Global in-flight HTTP request concurrency cap.
    pub http_concurrency: Arc<Semaphore>,
    /// Active `/api/events` and `POST /mcp` SSE stream concurrency cap.
    pub sse_concurrency: Arc<Semaphore>,
    /// Active `/api/console/ws` Guacamole tunnel concurrency cap.
    pub ws_concurrency: Arc<Semaphore>,
    /// Dedicated `/api/node/ws` worker session concurrency cap (outside `http_concurrency`, §8.2).
    pub node_ws_concurrency: Arc<Semaphore>,
    /// Dedicated `/api/node/artifacts/*` transfer concurrency cap (outside `http_concurrency`, §8.2).
    pub node_artifacts_concurrency: Arc<Semaphore>,
    /// Dedicated `/api/images/uploads/*` & `/api/packs/uploads/*` concurrency cap (outside `http_concurrency`, §6.4).
    pub uploads_concurrency: Arc<Semaphore>,
    /// Worker node automatic update & fleet rollout coordinator.
    pub node_updates: Arc<crate::services::node_updates::NodeUpdateCoordinator>,
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

/// Everything that differs between production, dev and tests.
pub struct Deps {
    pub config: Config,
    pub db: Db,
    pub nodes: Arc<NodeRegistry>,
    pub auth: Arc<dyn IdentityResolver>,
    pub probe: Arc<dyn HostProbe>,
    pub images: Arc<dyn ImageCatalog>,
    pub secrets: Arc<SecretBox>,
}

/// Fallible config-derived backends (`Storage`, [`ArtifactStore`], `trusted_proxies`, and optional
/// [`OidcAuth`]) initialized once at startup so binaries can fail fast before acquiring the leader
/// lock or opening the database without initializing backends twice.
pub struct StartupBackends {
    storage: Arc<Storage>,
    artifacts: Arc<dyn ArtifactStore>,
    trusted_proxies: Vec<ipnet::IpNet>,
    oidc: Option<Arc<OidcAuth>>,
    webhooks: WebhookDispatcher,
}

impl StartupBackends {
    /// Initialize all config-derived startup backends, failing immediately if the configured
    /// artifact store, `trusted_proxies`, or `[auth.oidc]` client cannot be constructed.
    ///
    /// # Errors
    ///
    /// Returns an error if `[artifacts]` (such as R2 credentials or endpoint), `trusted_proxies`,
    /// or `[auth.oidc]` (such as issuer/redirect URLs or `client_secret_file`) is invalid or
    /// unreadable.
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        let storage = Arc::new(Storage::new(config, Arc::new(RealFs)));
        let artifacts = build_artifact_store(config, storage.clone())
            .context("failed to initialize configured artifact store")?;
        let trusted_proxies = crate::ratelimit::parse_trusted_proxies(&config.trusted_proxies)
            .map_err(|e| anyhow::anyhow!("invalid trusted_proxies: {e}"))?;
        let oidc = config
            .auth
            .oidc
            .as_ref()
            .map(|cfg| {
                OidcAuth::new(
                    cfg,
                    config.public_origin.as_deref(),
                    config.auth.local.allow_insecure_lan_cookie,
                )
                .map(Arc::new)
            })
            .transpose()
            .context("failed to initialize configured [auth.oidc] client")?;
        let webhooks = WebhookDispatcher::new().map_err(|e| {
            anyhow::anyhow!("failed to initialize outbound webhook dispatcher: {e}")
        })?;
        Ok(Self {
            storage,
            artifacts,
            trusted_proxies,
            oidc,
            webhooks,
        })
    }
}

impl AppState {
    /// Construct shared application state, initializing configured artifact storage,
    /// `trusted_proxies`, and `[auth.oidc]` backends from `d.config`.
    ///
    /// # Errors
    ///
    /// Returns an error if [`StartupBackends::from_config`] fails.
    pub fn try_new(d: Deps) -> anyhow::Result<Self> {
        let backends = StartupBackends::from_config(&d.config)?;
        Ok(Self::from_parts(d, backends))
    }

    /// Construct shared application state from pre-initialized [`StartupBackends`].
    #[must_use]
    pub fn from_parts(d: Deps, backends: StartupBackends) -> Self {
        let events = EventBus::default();
        let reconcile = Arc::new(Notify::new());
        let shutdown = CancellationToken::new();
        let tracker = TaskTracker::new();
        let telemetry = Arc::new(TelemetryStore::new());
        let lifecycle = crate::lifecycle::Lifecycle::new();
        {
            let telemetry_stats = telemetry.clone();
            lifecycle.set_stats_listener(Arc::new(move |machine_id, ts, stats| {
                telemetry_stats.record_machine_at(machine_id, stats, ts);
            }));
            let telemetry_prune = telemetry.clone();
            lifecycle.set_prune_listener(Arc::new(move |keep| {
                telemetry_prune.retain_machines(keep);
            }));
        }

        let jobs = JobManager::new(
            d.db.clone(),
            events.clone(),
            d.config.job_workers,
            reconcile.clone(),
        );
        {
            let wh = backends.webhooks.clone();
            let db = d.db.clone();
            let secrets = d.secrets.clone();
            let shut = shutdown.clone();
            let trk = tracker.clone();
            jobs.set_on_failed(Arc::new(move |job| {
                let err_msg = job
                    .error
                    .as_ref()
                    .map_or_else(|| job.message.clone(), |e| e.message.clone());
                let title = match &job.machine_name {
                    Some(name) => format!("Job failed on {name}"),
                    None => format!("Job failed ({:?})", job.kind),
                };
                wh.emit_with(
                    db.clone(),
                    secrets.clone(),
                    shut.clone(),
                    &trk,
                    lab_core::WebhookEventKind::JobFailed,
                    title,
                    err_msg,
                    serde_json::json!({
                        "job_id": job.id,
                        "kind": job.kind,
                        "machine_id": job.machine_id,
                        "machine_name": job.machine_name,
                    }),
                );
            }));
        }

        let node_updates = Arc::new(crate::services::node_updates::NodeUpdateCoordinator::new());

        {
            let nodes_weak = Arc::downgrade(&d.nodes);
            let events_cb = events.clone();
            let telemetry_cb = telemetry.clone();
            let node_updates_cb = node_updates.clone();
            let wh = backends.webhooks.clone();
            let db = d.db.clone();
            let secrets = d.secrets.clone();
            let shut = shutdown.clone();
            let trk = tracker.clone();
            d.nodes.set_event_listener(Arc::new(move |ev| match ev {
                lab_node::NodeSessionEvent::Connected {
                    node_id,
                    capacity,
                    transport,
                    protocol_version: _,
                    boot_id,
                    target_triple: _,
                    update_report,
                    update_only,
                } => {
                    telemetry_cb.record_node(&node_id, &capacity, Some(&transport));
                    let restarting = node_updates_cb.is_node_restarting(&node_id);
                    if let Some(handle) = nodes_weak.upgrade().and_then(|n| n.get(&node_id)) {
                        let info = handle.node_info();
                        let display = info.name.clone();
                        let version = info.version.clone();
                        events_cb.send(crate::events::Event::Node(info));
                        node_updates_cb.notify_node_connected(
                            crate::services::node_updates::NodeReconnectEvent {
                                node_id: node_id.clone(),
                                version,
                                boot_id,
                                update_report,
                                update_only,
                            },
                        );
                        if !restarting {
                            wh.emit_with(
                                db.clone(),
                                secrets.clone(),
                                shut.clone(),
                                &trk,
                                lab_core::WebhookEventKind::NodeOnline,
                                format!("Compute node '{display}' online"),
                                format!("Worker node '{display}' ({node_id}) connected."),
                                serde_json::json!({
                                    "node_id": node_id,
                                    "node_name": display,
                                }),
                            );
                        }
                    }
                }
                lab_node::NodeSessionEvent::Heartbeat {
                    node_id,
                    capacity,
                    transport,
                } => {
                    telemetry_cb.record_node(&node_id, &capacity, Some(&transport));
                    let display =
                        if let Some(handle) = nodes_weak.upgrade().and_then(|n| n.get(&node_id)) {
                            let info = handle.node_info();
                            let name = info.name.clone();
                            events_cb.send(crate::events::Event::Node(info));
                            name
                        } else {
                            node_id.clone()
                        };

                    if capacity.disk_total_gib > 0
                        && capacity.disk_free_gib.saturating_mul(100) / capacity.disk_total_gib < 15
                    {
                        let key = format!("node_disk_low:{node_id}");
                        if wh.should_emit_deduped(&key, std::time::Instant::now()) {
                            let free_pct = capacity.disk_free_gib.saturating_mul(100)
                                / capacity.disk_total_gib;
                            wh.emit_with(
                                db.clone(),
                                secrets.clone(),
                                shut.clone(),
                                &trk,
                                lab_core::WebhookEventKind::NodeDiskLow,
                                format!("Low disk space on '{display}'"),
                                format!(
                                    "Node '{display}' has {} GiB free of {} GiB ({free_pct}% free).",
                                    capacity.disk_free_gib, capacity.disk_total_gib
                                ),
                                serde_json::json!({
                                    "node_id": node_id,
                                    "node_name": display,
                                    "disk_free_gib": capacity.disk_free_gib,
                                    "disk_total_gib": capacity.disk_total_gib,
                                    "free_pct": free_pct,
                                }),
                            );
                        }
                    }

                    let cpu_high = capacity
                        .cpu_usage_pct
                        .is_some_and(|c| c.is_finite() && c >= 90.0);
                    let load_high = capacity.load_avg_1m.is_some_and(|l| {
                        l.is_finite()
                            && f64::from(l) / f64::from(capacity.cpu_threads.max(1)) >= 1.5
                    });
                    if cpu_high || load_high {
                        let key = format!("node_high_load:{node_id}");
                        if wh.should_emit_deduped(&key, std::time::Instant::now()) {
                            wh.emit_with(
                                db.clone(),
                                secrets.clone(),
                                shut.clone(),
                                &trk,
                                lab_core::WebhookEventKind::NodeHighLoad,
                                format!("High load on '{display}'"),
                                format!(
                                    "Node '{display}' reported high host load (CPU: {:?}%, load 1m: {:?}, threads: {}).",
                                    capacity.cpu_usage_pct, capacity.load_avg_1m, capacity.cpu_threads
                                ),
                                serde_json::json!({
                                    "node_id": node_id,
                                    "node_name": display,
                                    "cpu_usage_pct": capacity.cpu_usage_pct,
                                    "load_avg_1m": capacity.load_avg_1m,
                                    "cpu_threads": capacity.cpu_threads,
                                }),
                            );
                        }
                    }
                }
                lab_node::NodeSessionEvent::Disconnected { node_id, reason } => {
                    let restarting = node_updates_cb.is_node_restarting(&node_id);
                    let display =
                        if let Some(handle) = nodes_weak.upgrade().and_then(|n| n.get(&node_id)) {
                            let info = handle.node_info();
                            let name = info.name.clone();
                            events_cb.send(crate::events::Event::Node(info));
                            name
                        } else {
                            node_id.clone()
                        };
                    if !restarting {
                        wh.emit_with(
                            db.clone(),
                            secrets.clone(),
                            shut.clone(),
                            &trk,
                            lab_core::WebhookEventKind::NodeOffline,
                            format!("Compute node '{display}' offline"),
                            format!("Worker node '{display}' ({node_id}) disconnected: {reason}"),
                            serde_json::json!({
                                "node_id": node_id,
                                "node_name": display,
                                "reason": reason,
                            }),
                        );
                    }
                }
            }));
        }

        let uploads = Arc::new(UploadManager::new());
        Self(Arc::new(Inner {
            storage: backends.storage,
            artifacts: backends.artifacts,
            uploads,
            config: d.config,
            db: d.db,
            nodes: d.nodes,
            events,
            jobs,
            auth: d.auth,
            probe: d.probe,
            images: d.images,
            secrets: d.secrets,
            reconcile,
            reconcile_lock: tokio::sync::Mutex::new(()),
            scheduler_lock: tokio::sync::Mutex::new(()),
            shutdown,
            tracker,
            consoles: ConsoleTickets::default(),
            active_consoles: ActiveConsoles::default(),
            hitl: crate::services::hitl::HitlManager::default(),
            trajectory: crate::services::trajectory::TrajectoryManager::default(),
            lifecycle,
            telemetry,
            webhooks: backends.webhooks,
            net: crate::netcond::NetState::default(),
            wifi: crate::wifi::WifiState::default(),
            ui_epochs: crate::services::guest::ui_tree::epoch::UiEpochStore::default(),
            display_geometry_cache: crate::services::guest::input::DisplayGeometryCache::default(),
            ratelimit: Arc::new(RateLimiters::default()),
            trusted_proxies: backends.trusted_proxies,
            session_revocations: Arc::new(SessionRevocationHub::default()),
            local_auth: Arc::new(LocalAuthState::default()),
            oidc: backends.oidc,
            node_join_failures: crate::ratelimit::RateLimiter::new(
                5,
                std::time::Duration::from_secs(300),
            ),
            http_concurrency: Arc::new(Semaphore::new(MAX_HTTP_IN_FLIGHT)),
            sse_concurrency: Arc::new(Semaphore::new(MAX_SSE_STREAMS)),
            ws_concurrency: Arc::new(Semaphore::new(MAX_CONSOLE_WS)),
            node_ws_concurrency: Arc::new(Semaphore::new(MAX_NODE_WS)),
            node_artifacts_concurrency: Arc::new(Semaphore::new(MAX_NODE_ARTIFACTS)),
            uploads_concurrency: Arc::new(Semaphore::new(MAX_UPLOADS)),
            node_updates,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::capacity::FixedProbe;
    use crate::config::{ArtifactBackend, ArtifactsConfig, Config, OidcConfig};
    use crate::db::TestDb;
    use crate::images::FakeImages;
    use crate::providers::NodeRegistry;
    use crate::secrets::SecretBox;
    use crate::test_support::{HeaderIdentity, roomy_host};

    use super::{AppState, Deps};

    fn test_deps(config: Config, db: crate::db::Db) -> Deps {
        Deps {
            config,
            db,
            nodes: Arc::new(NodeRegistry::new()),
            auth: Arc::new(HeaderIdentity),
            probe: Arc::new(FixedProbe::new(roomy_host())),
            images: Arc::new(FakeImages),
            secrets: Arc::new(SecretBox::ephemeral()),
        }
    }

    fn base_r2_config(secret_file: PathBuf) -> ArtifactsConfig {
        ArtifactsConfig {
            backend: ArtifactBackend::R2,
            endpoint: Some("https://acct.r2.cloudflarestorage.com".into()),
            bucket: Some("testlab-artifacts".into()),
            region: "auto".into(),
            access_key_id: Some("AKIAEXAMPLE".into()),
            secret_access_key: None,
            secret_access_key_file: Some(secret_file),
            allow_http: false,
            ..ArtifactsConfig::default()
        }
    }

    #[tokio::test]
    async fn try_new_fails_on_invalid_r2_config_instead_of_falling_back_to_local_fs() {
        let dir = tempfile::tempdir().unwrap();
        let test_db = TestDb::create().await.unwrap();

        // 1. Missing required R2 endpoint/bucket/credentials fails instead of falling back.
        let mut missing_fields = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            ..Config::default()
        };
        missing_fields.artifacts.backend = ArtifactBackend::R2;
        let err = AppState::try_new(test_deps(missing_fields, test_db.pool.clone()))
            .err()
            .expect("missing R2 fields must fail AppState::try_new");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("failed to initialize configured artifact store"),
            "unexpected error: {msg}"
        );
        assert!(
            msg.contains("artifacts.endpoint"),
            "unexpected error: {msg}"
        );

        // 2. Unreadable secret_access_key_file fails instead of falling back to LocalFs.
        let missing_secret = dir.path().join("does-not-exist.secret");
        let mut unreadable_secret = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            ..Config::default()
        };
        unreadable_secret.artifacts = base_r2_config(missing_secret);
        let err = AppState::try_new(test_deps(unreadable_secret, test_db.pool.clone()))
            .err()
            .expect("unreadable R2 secret_access_key_file must fail AppState::try_new");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("failed to initialize configured artifact store"),
            "unexpected error: {msg}"
        );
        assert!(
            msg.contains("secret_access_key_file"),
            "unexpected error: {msg}"
        );

        // 3. Empty secret_access_key_file fails instead of falling back to LocalFs.
        let empty_secret = dir.path().join("empty.secret");
        std::fs::write(&empty_secret, "   \n").unwrap();
        let mut empty_secret_cfg = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            ..Config::default()
        };
        empty_secret_cfg.artifacts = base_r2_config(empty_secret);
        let err = AppState::try_new(test_deps(empty_secret_cfg, test_db.pool.clone()))
            .err()
            .expect("empty R2 secret_access_key_file must fail AppState::try_new");
        let msg = format!("{err:#}");
        assert!(msg.contains("empty"), "unexpected error: {msg}");

        // 4. Valid R2 config succeeds and installs R2 backend (not LocalFs).
        let valid_secret = dir.path().join("valid.secret");
        std::fs::write(&valid_secret, "super-secret-r2-key\n").unwrap();
        let mut valid_cfg = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            ..Config::default()
        };
        valid_cfg.artifacts = base_r2_config(valid_secret);
        let state = AppState::try_new(test_deps(valid_cfg, test_db.pool.clone()))
            .expect("valid R2 config should succeed");
        assert_eq!(state.artifacts.backend(), ArtifactBackend::R2);
    }

    #[tokio::test]
    async fn try_new_fails_on_invalid_oidc_config_instead_of_setting_oidc_none() {
        let dir = tempfile::tempdir().unwrap();
        let test_db = TestDb::create().await.unwrap();

        // 1. Missing redirect_url and public_origin fails instead of leaving oidc = None.
        let mut missing_redirect = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            ..Config::default()
        };
        missing_redirect.auth.oidc = Some(OidcConfig {
            issuer_url: "https://idp.example.com".into(),
            client_id: "testlab".into(),
            ..OidcConfig::default()
        });
        let err = AppState::try_new(test_deps(missing_redirect, test_db.pool.clone()))
            .err()
            .expect("OIDC without redirect_url or public_origin must fail AppState::try_new");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("failed to initialize configured [auth.oidc] client"),
            "unexpected error: {msg}"
        );
        assert!(msg.contains("redirect_url"), "unexpected error: {msg}");

        // 2. Malformed issuer_url fails instead of leaving oidc = None.
        let mut bad_issuer = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            public_origin: Some("https://lab.example.com".into()),
            ..Config::default()
        };
        bad_issuer.auth.oidc = Some(OidcConfig {
            issuer_url: "https://[::1".into(),
            client_id: "testlab".into(),
            ..OidcConfig::default()
        });
        let err = AppState::try_new(test_deps(bad_issuer, test_db.pool.clone()))
            .err()
            .expect("invalid OIDC issuer_url must fail AppState::try_new");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("failed to initialize configured [auth.oidc] client"),
            "unexpected error: {msg}"
        );
        assert!(msg.contains("issuer_url"), "unexpected error: {msg}");

        // 3. Unreadable client_secret_file fails instead of leaving oidc = None.
        let mut missing_secret = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            public_origin: Some("https://lab.example.com".into()),
            ..Config::default()
        };
        missing_secret.auth.oidc = Some(OidcConfig {
            issuer_url: "https://idp.example.com".into(),
            client_id: "testlab".into(),
            client_secret_file: Some(dir.path().join("missing-oidc.secret")),
            ..OidcConfig::default()
        });
        let err = AppState::try_new(test_deps(missing_secret, test_db.pool.clone()))
            .err()
            .expect("unreadable OIDC client_secret_file must fail AppState::try_new");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("failed to initialize configured [auth.oidc] client"),
            "unexpected error: {msg}"
        );
        assert!(
            msg.contains("client_secret_file"),
            "unexpected error: {msg}"
        );

        // 4. Empty client_secret_file fails instead of leaving oidc = None.
        let empty_secret = dir.path().join("empty-oidc.secret");
        std::fs::write(&empty_secret, "  \n").unwrap();
        let mut empty_secret_cfg = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            public_origin: Some("https://lab.example.com".into()),
            ..Config::default()
        };
        empty_secret_cfg.auth.oidc = Some(OidcConfig {
            issuer_url: "https://idp.example.com".into(),
            client_id: "testlab".into(),
            client_secret_file: Some(empty_secret),
            ..OidcConfig::default()
        });
        let err = AppState::try_new(test_deps(empty_secret_cfg, test_db.pool.clone()))
            .err()
            .expect("empty OIDC client_secret_file must fail AppState::try_new");
        let msg = format!("{err:#}");
        assert!(msg.contains("empty"), "unexpected error: {msg}");

        // 5. Valid OIDC config succeeds and populates state.oidc.
        let valid_secret = dir.path().join("valid-oidc.secret");
        std::fs::write(&valid_secret, "oidc-client-secret-value\n").unwrap();
        let mut valid_cfg = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            public_origin: Some("https://lab.example.com".into()),
            ..Config::default()
        };
        valid_cfg.auth.oidc = Some(OidcConfig {
            issuer_url: "https://idp.example.com".into(),
            client_id: "testlab".into(),
            client_secret_file: Some(valid_secret),
            ..OidcConfig::default()
        });
        let state = AppState::try_new(test_deps(valid_cfg, test_db.pool.clone()))
            .expect("valid OIDC config should succeed");
        assert!(state.oidc.is_some());
    }

    #[tokio::test]
    async fn try_new_fails_on_invalid_trusted_proxies() {
        let dir = tempfile::tempdir().unwrap();
        let test_db = TestDb::create().await.unwrap();
        let cfg = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            trusted_proxies: vec!["not-a-cidr".into()],
            ..Config::default()
        };
        let err = AppState::try_new(test_deps(cfg, test_db.pool.clone()))
            .err()
            .expect("invalid trusted_proxies must fail AppState::try_new");
        let msg = format!("{err:#}");
        assert!(msg.contains("trusted_proxies"), "unexpected error: {msg}");
    }
}
