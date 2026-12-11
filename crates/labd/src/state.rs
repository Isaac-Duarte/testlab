//! Shared application state handed to every handler.

use std::ops::Deref;
use std::sync::Arc;

use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Maximum concurrent in-flight HTTP requests before shedding load with `503`.
pub const MAX_HTTP_IN_FLIGHT: usize = 256;
/// Maximum concurrent `/api/events` SSE connections before returning `503`.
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

use crate::artifacts::{ArtifactStore, LocalFsArtifactStore, UploadManager, build_artifact_store};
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
    /// Storage locations (data, library, archive): availability and free space.
    pub storage: Arc<Storage>,
    /// Unified central artifact store (`R2ArtifactStore` primary or `LocalFsArtifactStore` fallback, §6.1).
    pub artifacts: Arc<dyn ArtifactStore>,
    /// Scoped upload grant & pending resumable upload session coordinator (§6.4).
    pub uploads: Arc<UploadManager>,
    /// Expiry and idle auto-stop: settings, console sessions, clocks.
    pub lifecycle: crate::lifecycle::Lifecycle,
    /// Network conditions: what was applied, one apply at a time per machine.
    pub net: crate::netcond::NetState,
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
    /// Active `/api/events` SSE stream concurrency cap.
    pub sse_concurrency: Arc<Semaphore>,
    /// Active `/api/console/ws` Guacamole tunnel concurrency cap.
    pub ws_concurrency: Arc<Semaphore>,
    /// Dedicated `/api/node/ws` worker session concurrency cap (outside `http_concurrency`, §8.2).
    pub node_ws_concurrency: Arc<Semaphore>,
    /// Dedicated `/api/node/artifacts/*` transfer concurrency cap (outside `http_concurrency`, §8.2).
    pub node_artifacts_concurrency: Arc<Semaphore>,
    /// Dedicated `/api/images/uploads/*` & `/api/packs/uploads/*` concurrency cap (outside `http_concurrency`, §6.4).
    pub uploads_concurrency: Arc<Semaphore>,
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

impl AppState {
    pub fn new(d: Deps) -> Self {
        let events = EventBus::default();
        let reconcile = Arc::new(Notify::new());
        let jobs = JobManager::new(
            d.db.clone(),
            events.clone(),
            d.config.job_workers,
            reconcile.clone(),
        );
        let storage = Arc::new(Storage::new(&d.config, Arc::new(RealFs)));
        let artifacts: Arc<dyn ArtifactStore> =
            match build_artifact_store(&d.config, storage.clone()) {
                Ok(store) => store,
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        "failed to initialize configured artifact store; falling back to local_fs"
                    );
                    Arc::new(LocalFsArtifactStore::new(
                        d.config.data_dir.clone(),
                        storage.clone(),
                    ))
                }
            };
        let uploads = Arc::new(UploadManager::new());
        let trusted_proxies =
            crate::ratelimit::parse_trusted_proxies(&d.config.trusted_proxies).unwrap_or_default();
        let oidc = d.config.auth.oidc.as_ref().and_then(|cfg| {
            match OidcAuth::new(
                cfg,
                d.config.public_origin.as_deref(),
                d.config.auth.local.allow_insecure_lan_cookie,
            ) {
                Ok(client) => Some(Arc::new(client)),
                Err(e) => {
                    tracing::error!(error = %e, "failed to initialize OIDC client from config");
                    None
                }
            }
        });
        Self(Arc::new(Inner {
            storage,
            artifacts,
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
            shutdown: CancellationToken::new(),
            tracker: TaskTracker::new(),
            consoles: ConsoleTickets::default(),
            active_consoles: ActiveConsoles::default(),
            lifecycle: crate::lifecycle::Lifecycle::new(),
            net: crate::netcond::NetState::default(),
            ratelimit: Arc::new(RateLimiters::default()),
            trusted_proxies,
            session_revocations: Arc::new(SessionRevocationHub::default()),
            local_auth: Arc::new(LocalAuthState::default()),
            oidc,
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
        }))
    }
}
