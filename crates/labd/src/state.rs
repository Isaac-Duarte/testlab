//! Shared application state handed to every handler.

use std::ops::Deref;
use std::sync::Arc;

use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

/// Maximum concurrent in-flight HTTP requests before shedding load with `503`.
pub const MAX_HTTP_IN_FLIGHT: usize = 256;
/// Maximum concurrent `/api/events` SSE connections before returning `503`.
pub const MAX_SSE_STREAMS: usize = 32;
/// Maximum concurrent `/api/console/ws` Guacamole WebSocket tunnels before returning `503`.
pub const MAX_CONSOLE_WS: usize = 16;

use crate::auth::IdentityResolver;
use crate::capacity::HostProbe;
use crate::config::Config;
use crate::console::{ActiveConsoles, ConsoleTickets};
use crate::db::Db;
use crate::events::EventBus;
use crate::images::ImageCatalog;
use crate::jobs::JobManager;
use crate::providers::Registry;
use crate::ratelimit::RateLimiters;
use crate::secrets::SecretBox;
use crate::storage::{RealFs, Storage};

pub struct Inner {
    pub config: Config,
    pub db: Db,
    pub providers: Registry,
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
    /// Cancelled on shutdown; ends SSE streams, console tunnels and background tasks.
    pub shutdown: CancellationToken,
    /// Unredeemed console tokens (memory only).
    pub consoles: ConsoleTickets,
    /// Active browser console sessions per machine (memory only).
    pub active_consoles: ActiveConsoles,
    /// Storage locations (data, library, archive): availability and free space.
    pub storage: Arc<Storage>,
    /// Expiry and idle auto-stop: settings, console sessions, clocks.
    pub lifecycle: crate::lifecycle::Lifecycle,
    /// Network conditions: what was applied, one apply at a time per machine.
    pub net: crate::netcond::NetState,
    /// In-memory rate limiters (auth failures, machine create, guest exec).
    pub ratelimit: Arc<RateLimiters>,
    /// Global in-flight HTTP request concurrency cap.
    pub http_concurrency: Arc<Semaphore>,
    /// Active `/api/events` SSE stream concurrency cap.
    pub sse_concurrency: Arc<Semaphore>,
    /// Active `/api/console/ws` Guacamole tunnel concurrency cap.
    pub ws_concurrency: Arc<Semaphore>,
    /// Remote Apple Silicon Tart node session hub (present when `[tart] enabled = true`).
    pub tart_hub: Option<Arc<lab_tart::NodeHub>>,
    /// Lowercase hex SHA-256 digest of the configured `labnode_...` secret for `/api/node/ws`.
    pub tart_token_sha256: Option<String>,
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
    pub providers: Registry,
    pub auth: Arc<dyn IdentityResolver>,
    pub probe: Arc<dyn HostProbe>,
    pub images: Arc<dyn ImageCatalog>,
    pub secrets: Arc<SecretBox>,
}

impl AppState {
    pub fn new(d: Deps) -> Self {
        Self::with_tart(d, None, None)
    }

    /// Construct [`AppState`] with an optional remote Tart [`lab_tart::NodeHub`] and pre-resolved
    /// SHA-256 node token digest.
    pub fn with_tart(
        d: Deps,
        tart_hub: Option<Arc<lab_tart::NodeHub>>,
        tart_token_sha256: Option<String>,
    ) -> Self {
        let events = EventBus::default();
        let reconcile = Arc::new(Notify::new());
        let jobs = JobManager::new(
            d.db.clone(),
            events.clone(),
            d.config.job_workers,
            reconcile.clone(),
        );
        let storage = Arc::new(Storage::new(&d.config, Arc::new(RealFs)));
        let tart_token_sha256 =
            tart_token_sha256.or_else(|| d.config.tart.resolve_token_sha256().ok().flatten());
        Self(Arc::new(Inner {
            storage,
            config: d.config,
            db: d.db,
            providers: d.providers,
            events,
            jobs,
            auth: d.auth,
            probe: d.probe,
            images: d.images,
            secrets: d.secrets,
            reconcile,
            reconcile_lock: tokio::sync::Mutex::new(()),
            shutdown: CancellationToken::new(),
            consoles: ConsoleTickets::default(),
            active_consoles: ActiveConsoles::default(),
            lifecycle: crate::lifecycle::Lifecycle::new(),
            net: crate::netcond::NetState::default(),
            ratelimit: Arc::new(RateLimiters::default()),
            http_concurrency: Arc::new(Semaphore::new(MAX_HTTP_IN_FLIGHT)),
            sse_concurrency: Arc::new(Semaphore::new(MAX_SSE_STREAMS)),
            ws_concurrency: Arc::new(Semaphore::new(MAX_CONSOLE_WS)),
            tart_hub,
            tart_token_sha256,
        }))
    }
}
