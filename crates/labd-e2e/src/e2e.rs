//! E2E FAKE MODE: labd for browser tests and demos. Never part of a production build.
//!
//! Lives in the separate `labd-e2e` workspace crate (`crates/labd-e2e`). The real `labd`
//! crate and binary never depend on or reference this crate, and `./ci.sh` checks that its
//! build contains none of the markers below (see web/e2e/README.md, "Why this can't reach
//! production").
//!
//! What it adds on top of the normal app (`labd::app`):
//! * the [`FakeProvider`] for machines and a fixture-backed image library (no libvirt,
//!   no downloads);
//! * identity from the [`TEST_USER_HEADER`] header or [`TEST_USER_COOKIE`] cookie instead
//!   of local/OIDC sessions or API tokens;
//! * `POST /__test/reset` `{"fixture": "default"}`: throws the whole state away and seeds a
//!   fresh one from `<fixtures dir>/<name>.json` (see [`Fixture`]).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use lab_core::{
    BaseImageBootMode, CatalogResponse, ConsoleProtocol, ConsoleRecording, CustomImageInfo,
    CustomIsoInfo, DiskBus, GroupQuota, GroupRole, Image, ImageKind, ImageState, JobState,
    LabResult, MachineShareAccess, MachineVisibility, OsFamily, Quota, Role, SizePreset,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use labd::auth::{AuthMethod, Identity, IdentityResolver, ResolvedAuth};
use labd::capacity::FixedProbe;
use labd::catalog::Catalog;
use labd::config::Config;
use labd::db::{self, Db};
use labd::fake::FakeProvider;
use labd::images::store::{self, GuestRecord, ImageRecord};
use labd::images::{FakeImages, ImageCatalog, ImageLibrary, NewMachine, Prepared};
use labd::providers::{NodeHandle, NodeRegistry};
use labd::state::{AppState, Deps};
use labd::storage::{Fs, MountEntry, RealFs};

/// Header naming who a request is from (fake mode only). Value: a login, e.g.
/// `admin@example.com`; its role comes from the fixture.
pub const TEST_USER_HEADER: &str = "x-testlab-test-user";
/// Cookie alternative to [`TEST_USER_HEADER`] (what the browser tests use, so EventSource
/// and every other request carry it too).
pub const TEST_USER_COOKIE: &str = "testlab_test_user";
/// Logged at startup and returned by `/__test/reset`. `./ci.sh` greps the production binary
/// for it (and for the header name): it must not be there.
pub const FAKE_MODE_MARKER: &str = "TESTLAB-E2E-FAKE-MODE";

// ---------------------------------------------------------------------------------------
// Fixtures

/// Seed data for one fake-mode state. JSON, in `web/e2e/fixtures/<name>.json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    /// How long each fake VM operation (create, start, stop, snapshot, ...) takes, so jobs
    /// are visibly "running" before they're done. `--job-delay-ms` overrides it.
    #[serde(default = "default_delay")]
    pub job_delay_ms: u64,
    /// In order; give roles explicitly (the first user is not special here).
    #[serde(default)]
    pub users: Vec<FixtureUser>,
    /// Project/team groups seeded before machines.
    #[serde(default)]
    pub groups: Vec<FixtureGroup>,
    /// Images in the library, all ready. A golden image makes its OS creatable.
    #[serde(default)]
    pub images: Vec<FixtureImage>,
    /// Custom ISOs uploaded or registered outside the OS catalog, all ready unless `failed` is set.
    #[serde(default)]
    pub custom_isos: Vec<FixtureCustomIso>,
    #[serde(default)]
    pub machines: Vec<FixtureMachine>,
    /// Extra audit entries (machines and profiles above add their own).
    #[serde(default)]
    pub audit: Vec<FixtureAudit>,
    /// `PATCH /api/host/lifecycle` body (as the first admin), e.g. `{"idle_stop_hours": 4}`.
    #[serde(default)]
    pub lifecycle: Option<Value>,
    /// Put the archive on a simulated removable drive in this state (default: the archive
    /// is a plain folder in the data dir). Change it later with `POST /__test/archive-drive`.
    #[serde(default)]
    pub archive_drive: Option<DriveState>,
    /// Whether the fixture's users have already seen the first-login tour. Default
    /// true, so it doesn't cover the screens other tests look at; `false` shows it.
    #[serde(default = "default_true")]
    pub tour_seen: bool,
    /// Base images made from machines, ready; added after `machines`.
    #[serde(default)]
    pub custom_images: Vec<FixtureCustomImage>,
    /// Slow networks can be applied (default true). false = as on a host where labd
    /// lacks `CAP_NET_ADMIN`: the Slow options show as unavailable.
    #[serde(default = "default_true")]
    pub net_shaping: bool,
    /// Optional `PATCH /api/nodes/update-policy` body applied as the first admin.
    #[serde(default)]
    pub node_update_policy: Option<Value>,
}

/// A ready custom ISO in the library (`images.custom_iso`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureCustomIso {
    pub name: String,
    pub os: OsFamily,
    #[serde(default)]
    pub description: String,
    /// Login of the admin/user who uploaded it (defaults to the first admin).
    #[serde(default)]
    pub creator: Option<String>,
    /// Simulated file size in bytes (default 2 GiB).
    #[serde(default)]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub failed: Option<String>,
    #[serde(default)]
    pub required_node_labels: Vec<String>,
}

/// A project/team group seeded in an E2E fixture.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureGroup {
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub quota: Option<GroupQuota>,
    #[serde(default)]
    pub members: Vec<FixtureGroupMember>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureGroupMember {
    /// Login of a fixture user.
    pub user: String,
    #[serde(default)]
    pub role: GroupRole,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureMachineShare {
    /// Login of a fixture user.
    pub user: String,
    #[serde(default)]
    pub access: MachineShareAccess,
}

/// A ready custom base image, as if made from a fixture machine.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureCustomImage {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Login of a fixture user.
    pub creator: String,
    /// Name of the fixture machine it was made from.
    pub machine: String,
    /// Optional boot mode override (`generalized` or `raw`; defaults to `raw` if source machine
    /// is ISO-booted, otherwise `generalized`).
    #[serde(default)]
    pub boot_mode: Option<BaseImageBootMode>,
    #[serde(default)]
    pub required_node_labels: Vec<String>,
}

fn default_true() -> bool {
    true
}

/// A simulated removable archive drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveState {
    /// Mounted, with plenty of room.
    Connected,
    /// Not mounted: the archive "isn't connected".
    Unplugged,
    /// Mounted, but only [`FULL_DRIVE_FREE`] free.
    Full,
}

/// Free space on a `full` drive (less than any machine archive needs).
pub const FULL_DRIVE_FREE: u64 = 1 << 30;

fn default_delay() -> u64 {
    700
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureUser {
    pub login: String,
    /// Display name (default: the part of the login before `@`).
    #[serde(default)]
    pub name: Option<String>,
    pub role: Role,
    #[serde(default)]
    pub quota: Option<Quota>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureImage {
    /// Catalog id, e.g. `ubuntu-24.04-desktop` or `win11-24h2`.
    pub catalog_id: String,
    /// `golden` (default; the OS can be created) or `iso` (an installer: Windows then
    /// still needs its base image built).
    #[serde(default = "golden")]
    pub kind: ImageKind,
    /// A failed file (no data) with this error instead of a ready one, e.g. labd's
    /// "the build was cancelled".
    #[serde(default)]
    pub failed: Option<String>,
    #[serde(default)]
    pub required_node_labels: Vec<String>,
}

fn golden() -> ImageKind {
    ImageKind::Golden
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureMachine {
    /// Login of a fixture user.
    pub owner: String,
    pub name: String,
    /// Catalog id; needs a golden image in `images` (omit when `iso_image` is set).
    #[serde(default)]
    pub os_variant: String,
    /// Optional OS family override (inferred from `iso_image` or `os_variant`).
    #[serde(default)]
    pub os: Option<OsFamily>,
    /// Name of a fixture custom ISO (or catalog ISO id) to boot from on a blank disk.
    #[serde(default)]
    pub iso_image: Option<String>,
    /// Extra ISO names/catalog IDs to attach after creation.
    #[serde(default)]
    pub attached_isos: Vec<String>,
    #[serde(default)]
    pub disk_bus: Option<DiskBus>,
    #[serde(default)]
    pub secure_boot: Option<bool>,
    #[serde(default)]
    pub tpm: Option<bool>,
    #[serde(default = "small")]
    pub size: SizePreset,
    /// `running` (default), `stopped`, or `hibernated`.
    #[serde(default = "running")]
    pub state: String,
    #[serde(default)]
    pub shared: bool,
    /// Optional visibility override (`private`, `group`, `everyone`).
    #[serde(default)]
    pub visibility: Option<MachineVisibility>,
    /// Optional group slug from `fixture.groups`.
    #[serde(default)]
    pub group: Option<String>,
    /// Optional machine tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional direct user shares.
    #[serde(default)]
    pub shares: Vec<FixtureMachineShare>,
    /// Mark the machine as imported from the host (not created in Testlab).
    #[serde(default)]
    pub imported: bool,
    /// Take the automatic "clean" snapshot when it's created.
    #[serde(default)]
    pub clean_snapshot: bool,
    /// More snapshots, taken in order after it's created.
    #[serde(default)]
    pub snapshots: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
    /// Deletes itself this many days after the reset (`expires_in_days` of the create).
    #[serde(default)]
    pub expires_in_days: Option<u32>,
    /// "Keep running" on (never stopped for being idle).
    #[serde(default)]
    pub keep_running: bool,
    /// Pretend it has been idle this long already (fake mode only): its last activity
    /// and state change are moved back, and so is labd's start (the idle floor).
    #[serde(default)]
    pub idle_for_minutes: Option<u64>,
    /// Its network condition, a `PUT /api/machines/{id}/network` body, e.g.
    /// `{"mode": "offline"}` or `{"mode": "slow", "preset": "slow_wan"}`.
    #[serde(default)]
    pub network: Option<Value>,
    /// Pre-seeded `.guac` session recordings for E2E playback tests.
    #[serde(default)]
    pub recordings: Vec<FixtureRecording>,
    /// Simulated live console viewers (e.g. to verify active viewer badges in E2E tests).
    #[serde(default)]
    pub active_consoles: Vec<FixtureActiveConsole>,
}

/// A seeded `.guac` session recording on a fixture machine.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureRecording {
    /// Login of the user who recorded the session (defaults to machine owner).
    #[serde(default)]
    pub started_by: Option<String>,
    /// Duration in seconds (default 12).
    #[serde(default = "default_rec_duration")]
    pub duration_secs: u64,
    /// Protocol (`vnc`, `rdp`, `ssh`; default `vnc`).
    #[serde(default = "default_vnc")]
    pub protocol: ConsoleProtocol,
    /// Minutes ago when the recording started (default 15).
    #[serde(default = "default_rec_ago")]
    pub minutes_ago: u64,
    /// Whether the recording hit the size cap.
    #[serde(default)]
    pub capped: bool,
}

fn default_rec_duration() -> u64 {
    12
}

fn default_vnc() -> ConsoleProtocol {
    ConsoleProtocol::Vnc
}

fn default_rec_ago() -> u64 {
    15
}

/// A simulated active console viewer on a fixture machine (kept alive until next reset).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureActiveConsole {
    pub user: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_vnc")]
    pub protocol: ConsoleProtocol,
}

fn small() -> SizePreset {
    SizePreset::Small
}

fn running() -> String {
    "running".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureAudit {
    /// Login of a fixture user; none = labd itself.
    #[serde(default)]
    pub actor: Option<String>,
    pub action: String,
    #[serde(default = "machine_kind")]
    pub target_kind: String,
    /// For machines: the fixture machine's name (replaced by its id).
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub detail: Value,
}

fn machine_kind() -> String {
    "machine".into()
}

impl Fixture {
    pub fn load(dir: &Path, name: &str) -> anyhow::Result<Self> {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            anyhow::bail!("fixture names are letters, digits, '-' and '_': {name:?}");
        }
        let path = dir.join(format!("{name}.json"));
        let text = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("can't read fixture {}: {e}", path.display()))?;
        serde_json::from_str(&text)
            .map_err(|e| anyhow::anyhow!("invalid fixture {}: {e}", path.display()))
    }
}

/// What a reset seeded: ids by login / name, so tests can open pages directly.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Seeded {
    pub marker: &'static str,
    pub fixture: String,
    pub users: HashMap<String, Uuid>,
    pub groups: HashMap<String, Uuid>,
    pub machines: HashMap<String, Uuid>,
}

// ---------------------------------------------------------------------------------------
// Identity

/// Who a request is from: [`TEST_USER_HEADER`], else the [`TEST_USER_COOKIE`] cookie,
/// else nobody (the "Couldn't identify you" screen).
pub struct TestIdentity {
    names: Arc<RwLock<HashMap<String, String>>>,
}

pub fn identity_from(headers: &HeaderMap) -> Option<String> {
    let header = headers
        .get(TEST_USER_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let cookie = || {
        headers
            .get_all(axum::http::header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|kv| kv.trim().split_once('='))
            .find(|(k, _)| *k == TEST_USER_COOKIE)
            .map(|(_, v)| v.replace("%40", "@"))
    };
    header
        .or_else(cookie)
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty())
}

#[async_trait]
impl IdentityResolver for TestIdentity {
    async fn identify(
        &self,
        _: Option<SocketAddr>,
        h: &HeaderMap,
    ) -> LabResult<Option<ResolvedAuth>> {
        Ok(identity_from(h).map(|login| {
            let display_name = labd::read_unpoison(&self.names)
                .get(&login)
                .cloned()
                .unwrap_or_else(|| login.split('@').next().unwrap_or(&login).to_owned());
            ResolvedAuth {
                identity: Identity {
                    login,
                    display_name,
                },
                method: AuthMethod::Dev,
            }
        }))
    }
}

// ---------------------------------------------------------------------------------------
// Images: the real library's bookkeeping (what's ready, why an OS can't be used yet) over
// fake files; machines get a fake base image.

pub struct FixtureImages {
    pub library: ImageLibrary,
    provider: Arc<FakeProvider>,
}

#[async_trait]
impl ImageCatalog for FixtureImages {
    async fn check(&self, db: &Db, os: &OsFamily, os_variant: &str) -> LabResult<()> {
        self.library.check(db, os, os_variant).await
    }
    async fn prepare(&self, db: &Db, m: &NewMachine) -> LabResult<Prepared> {
        if let Some(iso_id) = m.iso_image {
            self.library.check_iso(db, iso_id).await?;
            return FakeImages.prepare(db, m).await;
        }
        match m.base_image {
            Some(id) => {
                let rec = self
                    .library
                    .check_custom(db, &m.os, &m.os_variant, id)
                    .await?;
                let raw = rec
                    .image
                    .custom
                    .as_ref()
                    .is_some_and(|c| c.boot_mode == BaseImageBootMode::Raw);
                // Linked to the custom image, so "used by" and the delete refusal show.
                let mut p = FakeImages.prepare(db, m).await?;
                p.base_image_id = Some(id);
                if raw {
                    p.raw_boot = true;
                    return Ok(p);
                }
                let hostname = format!("TL-{}", &m.id.simple().to_string()[..8]).to_uppercase();
                // Create jobs always wait until the guest reports its expected hostname.
                labd::lock_unpoison(&self.provider.hostnames)
                    .insert(m.backend_ref.clone(), hostname.clone());
                p.guest = Some(GuestRecord {
                    machine_id: m.id,
                    image_id: Some(id),
                    hostname,
                    username: labd::images::seed::GUEST_USER.into(),
                    password: "e2e-not-a-secret".into(),
                    seed_path: None,
                });
                return Ok(p);
            }
            None => self.library.check(db, &m.os, &m.os_variant).await?,
        }
        FakeImages.prepare(db, m).await
    }
    async fn release(&self, _: Option<&GuestRecord>) {}
    async fn catalog(&self, db: &Db) -> LabResult<CatalogResponse> {
        self.library.catalog(db).await
    }
    fn library(&self) -> Option<&ImageLibrary> {
        Some(&self.library)
    }
}

// ---------------------------------------------------------------------------------------
// The lab: one current state, replaced on every reset.

pub struct Options {
    /// Parent of every state's data dir (a temp dir).
    pub data_dir: PathBuf,
    pub fixtures_dir: PathBuf,
    /// Overrides the fixture's `job_delay_ms`.
    pub job_delay_ms: Option<u64>,
}

struct Current {
    state: AppState,
    router: Router,
    dir: PathBuf,
    reconciler: tokio::task::JoinHandle<()>,
    lifecycle: tokio::task::JoinHandle<()>,
    netcond: tokio::task::JoinHandle<()>,
    /// The simulated archive drive's state, when the fixture has one.
    drive: Option<Arc<RwLock<DriveState>>>,
    /// Holds RAII guards for fixture-seeded simulated active console sessions.
    _console_guards: Vec<labd::console::ActiveConsoleGuard>,
    /// Isolated PostgreSQL test database; dropped cleanly when replaced by a reset or shutdown.
    test_db: db::TestDb,
}

pub struct FakeLab {
    opts: Options,
    names: Arc<RwLock<HashMap<String, String>>>,
    current: RwLock<Option<Current>>,
    /// Serialises resets.
    resetting: tokio::sync::Mutex<u64>,
}

impl FakeLab {
    pub fn new(opts: Options) -> Arc<Self> {
        Arc::new(Self {
            opts,
            names: Arc::default(),
            current: RwLock::new(None),
            resetting: tokio::sync::Mutex::new(0),
        })
    }

    /// The app every non-`/__test` request goes to.
    fn router(&self) -> Option<Router> {
        labd::read_unpoison(&self.current)
            .as_ref()
            .map(|c| c.router.clone())
    }

    /// Replace the state with a fresh one seeded from fixture `name`.
    pub async fn reset(&self, name: &str, job_delay_ms: Option<u64>) -> anyhow::Result<Seeded> {
        let mut n = self.resetting.lock().await;
        *n += 1;
        let fixture = Fixture::load(&self.opts.fixtures_dir, name)?;
        let dir = self.opts.data_dir.join(format!("state-{n}"));
        std::fs::create_dir_all(&dir)?;

        let new_names: HashMap<String, String> = fixture
            .users
            .iter()
            .map(|u| {
                let login = u.login.trim().to_lowercase();
                let name = u
                    .name
                    .clone()
                    .unwrap_or_else(|| login.split('@').next().unwrap_or(&login).to_owned());
                (login, name)
            })
            .collect();
        // Keep `self.names` untouched until `seed()` succeeds; the candidate state gets its own
        // name map so a failed reset never corrupts the currently active fixture's identities.
        let candidate_names = Arc::new(RwLock::new(new_names.clone()));

        let built = async {
            let (state, provider, drive, test_db) = build_state(
                &dir,
                candidate_names,
                fixture.archive_drive,
                fixture.net_shaping,
            )
            .await?;
            let router = labd::app(state.clone());
            let (mut seeded, console_guards) = seed(&state, &router, &fixture).await?;
            seeded.fixture = name.to_owned();
            // Seeding's instant fake jobs aren't durations to estimate from: the screens
            // start with the catalog's figures.
            sqlx::query("DELETE FROM job_timings")
                .execute(&state.db)
                .await?;
            Ok::<_, anyhow::Error>((
                state,
                provider,
                drive,
                test_db,
                router,
                seeded,
                console_guards,
            ))
        }
        .await;

        let (state, provider, drive, test_db, router, seeded, console_guards) = match built {
            Ok(ok) => ok,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(e);
            }
        };

        let delay = Duration::from_millis(
            job_delay_ms
                .or(self.opts.job_delay_ms)
                .unwrap_or(fixture.job_delay_ms),
        );
        *labd::lock_unpoison(&provider.create_delay) = delay;
        *labd::lock_unpoison(&provider.op_delay) = delay;
        let reconciler = labd::reconciler::spawn(state.clone());
        let lifecycle = labd::lifecycle::spawn(state.clone());
        let netcond = labd::netcond::spawn(state.clone());
        let db_name = test_db.name().to_owned();
        *labd::write_unpoison(&self.names) = new_names;
        let old = labd::write_unpoison(&self.current).replace(Current {
            state,
            router,
            dir,
            reconciler,
            lifecycle,
            netcond,
            drive,
            _console_guards: console_guards,
            test_db,
        });
        if let Some(old) = old {
            // Ends its SSE streams (browsers reconnect to the new state), reconciler and jobs.
            old.state.shutdown.cancel();
            old.state.jobs.cancel_all();
            old.reconciler.abort();
            old.lifecycle.abort();
            old.netcond.abort();
            old.state.db.close().await;
            let old_dir = old.dir.clone();
            // Drop `old` (whose `TestDb::drop` runs `DROP DATABASE ... WITH (FORCE)`) and remove
            // the old `state-<n>` directory off the Tokio worker thread so repeated resets never
            // leak PostgreSQL databases, pools, or disk space.
            tracing::debug!(db = %old.test_db.name(), "dropping replaced e2e test database");
            let _ = tokio::task::spawn_blocking(move || {
                drop(old);
                let _ = std::fs::remove_dir_all(&old_dir);
            })
            .await;
        }
        tracing::info!(fixture = name, db = %db_name, "{FAKE_MODE_MARKER}: state reset");
        Ok(seeded)
    }

    /// Stop the current state's streams, reconciler and jobs (for a graceful exit).
    pub fn shutdown(&self) {
        if let Some(c) = labd::write_unpoison(&self.current).take() {
            c.state.shutdown.cancel();
            c.state.jobs.cancel_all();
            c.reconciler.abort();
            c.lifecycle.abort();
            c.netcond.abort();
            let dir = c.dir.clone();
            drop(c);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// `/__test/*` plus everything else forwarded to the current app.
    pub fn app(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/__test/reset", post(reset_handler))
            .route("/__test/archive-drive", post(drive_handler))
            .route("/__test/lifecycle-pass", post(lifecycle_handler))
            .fallback(forward)
            .with_state(self.clone())
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ResetRequest {
    #[serde(default)]
    fixture: Option<String>,
    #[serde(default)]
    job_delay_ms: Option<u64>,
}

async fn reset_handler(State(lab): State<Arc<FakeLab>>, body: axum::body::Bytes) -> Response {
    let req: ResetRequest = if body.is_empty() {
        ResetRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
        }
    };
    let name = req.fixture.unwrap_or_else(|| "default".into());
    match lab.reset(&name, req.job_delay_ms).await {
        Ok(s) => axum::Json(s).into_response(),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "reset failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({ "error": format!("{e:#}") })),
            )
                .into_response()
        }
    }
}

/// `POST /__test/lifecycle-pass`: run labd's expiry and idle-stop pass now (it otherwise
/// runs once a minute), e.g. to stop a fixture machine that has been idle for hours.
async fn lifecycle_handler(State(lab): State<Arc<FakeLab>>) -> Response {
    let state = labd::read_unpoison(&lab.current)
        .as_ref()
        .map(|c| c.state.clone());
    let Some(st) = state else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no state yet").into_response();
    };
    let now = st.lifecycle.now();
    match labd::lifecycle::sweep(&st, now).await {
        Ok(r) => axum::Json(json!({ "report": format!("{r:?}") })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DriveRequest {
    state: DriveState,
}

/// `POST /__test/archive-drive {"state": "unplugged"}`: plug, unplug or fill the simulated
/// archive drive (the fixture must have `archive_drive`).
async fn drive_handler(State(lab): State<Arc<FakeLab>>, body: axum::body::Bytes) -> Response {
    let req: DriveRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let cur = labd::read_unpoison(&lab.current);
    match cur.as_ref().and_then(|c| c.drive.as_ref()) {
        Some(d) => {
            *labd::write_unpoison(d) = req.state;
            axum::Json(json!({ "state": req.state })).into_response()
        }
        None => (
            StatusCode::CONFLICT,
            axum::Json(json!({ "error": "this fixture has no archive_drive" })),
        )
            .into_response(),
    }
}

async fn forward(State(lab): State<Arc<FakeLab>>, req: Request) -> Response {
    match lab.router() {
        Some(r) => r.oneshot(req).await.into_response(),
        None => (StatusCode::SERVICE_UNAVAILABLE, "no fixture loaded yet").into_response(),
    }
}

/// The real filesystem, plus a simulated removable drive at `mount` (the archive's): listed
/// as mounted unless unplugged, on its own device, and nearly full when `Full`.
struct DriveFs {
    mount: PathBuf,
    state: Arc<RwLock<DriveState>>,
}

impl DriveFs {
    fn on_drive(&self, p: &Path) -> bool {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_owned())
            .starts_with(&self.mount)
    }
}

impl Fs for DriveFs {
    fn is_dir(&self, p: &Path) -> bool {
        RealFs.is_dir(p)
    }
    fn exists(&self, p: &Path) -> bool {
        RealFs.exists(p)
    }
    fn dev(&self, p: &Path) -> Option<u64> {
        if self.on_drive(p) && *labd::read_unpoison(&self.state) != DriveState::Unplugged {
            return Some(0xE2E);
        }
        RealFs.dev(p)
    }
    fn statvfs(&self, p: &Path) -> Option<(u64, u64)> {
        if self.on_drive(p) {
            match *labd::read_unpoison(&self.state) {
                DriveState::Connected => return Some((2 << 40, 1 << 40)),
                DriveState::Full => return Some((2 << 40, FULL_DRIVE_FREE)),
                DriveState::Unplugged => {}
            }
        }
        RealFs.statvfs(p)
    }
    fn writable(&self, p: &Path) -> bool {
        RealFs.writable(p)
    }
    fn canonicalize(&self, p: &Path) -> Option<PathBuf> {
        RealFs.canonicalize(p)
    }
    fn mounts(&self) -> Option<Vec<MountEntry>> {
        let mut m = RealFs.mounts().unwrap_or_default();
        if *labd::read_unpoison(&self.state) != DriveState::Unplugged {
            m.push(MountEntry {
                mount_point: self.mount.clone(),
                majmin: "0:3634".into(),
                fstype: "ext4".into(),
                source: "/dev/e2e-archive-drive".into(),
            });
        }
        Some(m)
    }
    fn read_to_string(&self, p: &Path) -> Option<String> {
        RealFs.read_to_string(p)
    }
    fn read_dir_names(&self, p: &Path) -> Vec<String> {
        RealFs.read_dir_names(p)
    }
    fn create_dir_all(&self, p: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(p)
    }
}

/// A full labd over `dir`: isolated PostgreSQL `TestDb`, `FakeProvider`, fixture images, test identities.
async fn build_state(
    dir: &Path,
    names: Arc<RwLock<HashMap<String, String>>>,
    drive: Option<DriveState>,
    net_shaping: bool,
) -> anyhow::Result<(
    AppState,
    Arc<FakeProvider>,
    Option<Arc<RwLock<DriveState>>>,
    db::TestDb,
)> {
    // The simulated drive's mount point: a folder in the temp dir.
    let drive_dir = drive
        .map(|_| -> anyhow::Result<PathBuf> {
            let d = dir.join("archive-drive");
            std::fs::create_dir_all(&d)?;
            Ok(d.canonicalize()?)
        })
        .transpose()?;
    let test_db = db::TestDb::create().await?;
    let config = Config {
        archive_dir: drive_dir.as_ref().map(|d| d.join("testlab-archive")),
        archive_mount: drive_dir.clone(),
        data_dir: dir.to_owned(),
        database_url: test_db.url.clone(),
        // Never the production key: nothing here is read.
        key_file: dir.join("key"),
        libvirt_uri: String::new(),
        // Never the host's guacd: it would open the fake console endpoint (127.0.0.1:5900),
        // which on a lab host can be a real VM's screen. A dead port: consoles fail fast.
        guacd_addr: "127.0.0.1:9".into(),
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        // The fake provider never runs tc; a non-default command marks slow networks
        // as available (the default `tc` needs CAP_NET_ADMIN, which labd-e2e doesn't have).
        tc_command: if net_shaping {
            vec!["true".into()]
        } else {
            Config::default().tc_command
        },
        ..Config::default()
    };
    let db = test_db.pool.clone();
    db::ensure_local_node(
        &db,
        lab_core::ProviderKind::Libvirt,
        config.memory_reserve_mib,
    )
    .await?;
    let provider = Arc::new(FakeProvider::new());
    let nodes = Arc::new(NodeRegistry::new());
    let local_node = Arc::new(NodeHandle::local(
        db::LOCAL_NODE_ID,
        "Local host",
        provider.clone(),
        config.memory_reserve_mib,
    ));
    if !net_shaping {
        let mut caps = local_node.capabilities();
        caps.net_slow_tc = false;
        local_node.set_local_capabilities(caps);
    }
    nodes.register(local_node);
    let images = FixtureImages {
        library: ImageLibrary::new(Catalog::embedded().clone(), config.data_dir.clone()),
        provider: provider.clone(),
    };
    let state = AppState::try_new(Deps {
        config,
        db,
        nodes,
        auth: Arc::new(TestIdentity { names }),
        probe: Arc::new(FixedProbe::new(labd::test_support::roomy_host())),
        images: Arc::new(images),
        secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
    })?;
    labd::lifecycle::init(&state).await?;
    let drive = match (drive, drive_dir) {
        (Some(d), Some(mount)) => {
            let shared = Arc::new(RwLock::new(d));
            state.storage.replace_fs(Arc::new(DriveFs {
                mount,
                state: shared.clone(),
            }));
            Some(shared)
        }
        _ => None,
    };
    Ok((state, provider, drive, test_db))
}

// ---------------------------------------------------------------------------------------
// Seeding: through the real API where there is one, so seeded data looks like real data.

async fn call(
    router: &Router,
    method: &str,
    uri: &str,
    user: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header(TEST_USER_HEADER, user);
    let req = if let Some(b) = body {
        req.header("content-type", "application/json")
            .body(Body::from(b.to_string()))
    } else {
        req = req.header("content-length", "0");
        req.body(Body::empty())
    }
    .expect("request");
    let resp = router.clone().oneshot(req).await.expect("infallible");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn ok(
    router: &Router,
    method: &str,
    uri: &str,
    user: &str,
    body: Option<Value>,
) -> anyhow::Result<Value> {
    let (s, v) = call(router, method, uri, user, body).await;
    if !s.is_success() {
        anyhow::bail!("seeding: {method} {uri} as {user} answered {s}: {v}");
    }
    Ok(v)
}

async fn wait_job(st: &AppState, id: &Value) -> anyhow::Result<()> {
    let id: Uuid = id
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("seeding: no job id in {id}"))?;
    for _ in 0..1000 {
        if let Some(j) = db::get_job(&st.db, id).await? {
            match j.state {
                JobState::Succeeded => return Ok(()),
                JobState::Failed | JobState::Cancelled => {
                    anyhow::bail!(
                        "seeding: job {} ended {:?}: {:?}",
                        j.message,
                        j.state,
                        j.error
                    )
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    anyhow::bail!("seeding: job {id} didn't finish")
}

async fn seed(
    st: &AppState,
    router: &Router,
    f: &Fixture,
) -> anyhow::Result<(Seeded, Vec<labd::console::ActiveConsoleGuard>)> {
    let mut out = Seeded {
        marker: FAKE_MODE_MARKER,
        ..Seeded::default()
    };
    let mut console_guards = Vec::new();
    // Users, in order, with the fixture's roles and quotas.
    for u in &f.users {
        let login = u.login.trim().to_lowercase();
        let name = u.name.clone().unwrap_or_default();
        let (user, _) = db::upsert_user(&st.db, &login, &name).await?;
        let quota = u.quota.clone().unwrap_or(user.quota.clone());
        db::update_user(&st.db, user.id, &u.role, &quota).await?;
        if f.tour_seen {
            labd::api::tour::set(&st.db, user.id, true).await?;
        }
        out.users.insert(login, user.id);
    }
    let admin = f
        .users
        .iter()
        .find(|u| u.role == Role::Admin)
        .map(|u| u.login.trim().to_lowercase());

    // Groups and memberships (seeded before machines so machines can reference group slugs).
    for g in &f.groups {
        let group = db::create_group(&st.db, &g.slug, &g.name, &g.description, g.quota.as_ref())
            .await
            .map_err(|e| anyhow::anyhow!("fixture group {}: {e}", g.slug))?;
        for mem in &g.members {
            let login = mem.user.trim().to_lowercase();
            let uid = *out.users.get(&login).ok_or_else(|| {
                anyhow::anyhow!("fixture group {}: unknown member {:?}", g.slug, mem.user)
            })?;
            db::upsert_group_member(&st.db, group.id, uid, mem.role)
                .await
                .map_err(|e| anyhow::anyhow!("fixture group {} member: {e}", g.slug))?;
        }
        out.groups.insert(g.slug.clone(), group.id);
    }

    // Images: ready records (fake files) in the library.
    let catalog = Catalog::embedded();
    for img in &f.images {
        let entry = catalog
            .require(&img.catalog_id)
            .map_err(|e| anyhow::anyhow!("fixture image: {e}"))?;
        let file = match img.kind {
            ImageKind::Golden => format!("images/golden/{}.qcow2", img.catalog_id),
            ImageKind::Iso => format!("images/iso/{}.iso", img.catalog_id),
        };
        store::insert_image(
            &st.db,
            &ImageRecord {
                image: Image {
                    id: Uuid::new_v4(),
                    catalog_id: img.catalog_id.clone(),
                    kind: img.kind,
                    name: entry.name().to_owned(),
                    path: st.config.data_dir.join(file).to_string_lossy().into_owned(),
                    state: if img.failed.is_some() {
                        ImageState::Failed
                    } else {
                        ImageState::Ready
                    },
                    size_bytes: img.failed.is_none().then_some(4 << 30),
                    sha256: img.failed.is_none().then(|| "0".repeat(64)),
                    managed: true,
                    used_by: 0,
                    used_by_names: vec![],
                    job_id: None,
                    error: img.failed.clone(),
                    created_at: db::now(),
                    custom: None,
                    custom_iso: None,
                    baked_packs: Vec::new(),
                    required_node_labels: img.required_node_labels.clone(),
                },
                source_url: None,
                built_from: None,
            },
        )
        .await?;
    }

    // Custom ISOs: ready records in the library.
    let mut iso_ids: HashMap<String, (Uuid, OsFamily)> = HashMap::new();
    for ci in &f.custom_isos {
        let creator_login = ci
            .creator
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .or_else(|| admin.clone())
            .ok_or_else(|| anyhow::anyhow!("fixture custom ISO {}: no creator/admin", ci.name))?;
        let created_by = *out
            .users
            .get(&creator_login)
            .ok_or_else(|| anyhow::anyhow!("fixture custom ISO {}: unknown creator", ci.name))?;
        let id = Uuid::new_v4();
        let slug = id.simple().to_string();
        store::insert_image(
            &st.db,
            &ImageRecord {
                image: Image {
                    id,
                    catalog_id: labd::images::CUSTOM_CATALOG_ID.to_owned(),
                    kind: ImageKind::Iso,
                    name: ci.name.clone(),
                    path: st
                        .config
                        .data_dir
                        .join(format!("images/iso/custom-{slug}.iso"))
                        .to_string_lossy()
                        .into_owned(),
                    state: if ci.failed.is_some() {
                        ImageState::Failed
                    } else {
                        ImageState::Ready
                    },
                    size_bytes: ci
                        .failed
                        .is_none()
                        .then_some(ci.size_bytes.unwrap_or(2 << 30)),
                    sha256: ci.failed.is_none().then(|| format!("{slug:0<64}")),
                    managed: true,
                    used_by: 0,
                    used_by_names: vec![],
                    job_id: None,
                    error: ci.failed.clone(),
                    created_at: db::now(),
                    custom: None,
                    custom_iso: Some(CustomIsoInfo {
                        description: ci.description.clone(),
                        os: ci.os,
                        created_by,
                        created_by_login: creator_login,
                    }),
                    baked_packs: Vec::new(),
                    required_node_labels: ci.required_node_labels.clone(),
                },
                source_url: None,
                built_from: None,
            },
        )
        .await?;
        iso_ids.insert(ci.name.clone(), (id, ci.os));
    }

    // Machines: created, snapshotted, shared and stopped through the API.
    for m in &f.machines {
        let owner = m.owner.trim().to_lowercase();
        let create_body = if let Some(ref iso_name) = m.iso_image {
            let (iso_id, iso_os) = iso_ids.get(iso_name).copied().ok_or_else(|| {
                anyhow::anyhow!(
                    "fixture machine {}: unknown iso_image {:?}",
                    m.name,
                    iso_name
                )
            })?;
            let mut body = json!({
                "name": m.name,
                "os": m.os.unwrap_or(iso_os),
                "size": m.size,
                "iso_image_id": iso_id,
                "expires_in_days": m.expires_in_days,
            });
            if let Some(bus) = m.disk_bus {
                body["disk_bus"] = json!(bus);
            }
            if let Some(sb) = m.secure_boot {
                body["secure_boot"] = json!(sb);
            }
            if let Some(tpm) = m.tpm {
                body["tpm"] = json!(tpm);
            }
            body
        } else {
            let entry = catalog
                .os
                .iter()
                .find(|o| o.id == m.os_variant)
                .ok_or_else(|| anyhow::anyhow!("fixture machine {}: unknown os_variant", m.name))?;
            json!({
                "name": m.name,
                "os": entry.os,
                "os_variant": m.os_variant,
                "size": m.size,
                "take_clean_snapshot": m.clean_snapshot,
                "expires_in_days": m.expires_in_days,
            })
        };
        let created = ok(router, "POST", "/api/machines", &owner, Some(create_body)).await?;
        wait_job(st, &created["job"]["id"]).await?;
        let id = created["machine"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        for extra_iso in &m.attached_isos {
            let iso_id = iso_ids.get(extra_iso).map(|(id, _)| *id).ok_or_else(|| {
                anyhow::anyhow!(
                    "fixture machine {}: unknown attached_iso {:?}",
                    m.name,
                    extra_iso
                )
            })?;
            let job = ok(
                router,
                "POST",
                &format!("/api/machines/{id}/media"),
                &owner,
                Some(json!({ "image_id": iso_id })),
            )
            .await?;
            wait_job(st, &job["id"]).await?;
        }
        for s in &m.snapshots {
            let job = ok(
                router,
                "POST",
                &format!("/api/machines/{id}/snapshots"),
                &owner,
                Some(json!({ "name": s, "description": "" })),
            )
            .await?;
            wait_job(st, &job["id"]).await?;
        }
        if m.shared
            || m.visibility.is_some()
            || m.group.is_some()
            || !m.tags.is_empty()
            || !m.shares.is_empty()
            || m.notes.is_some()
        {
            let mut patch = json!({});
            if let Some(vis) = m.visibility {
                patch["visibility"] = json!(vis);
            } else if m.shared {
                patch["shared"] = json!(true);
            }
            if let Some(ref slug) = m.group {
                let gid = *out.groups.get(slug).ok_or_else(|| {
                    anyhow::anyhow!("fixture machine {}: unknown group {:?}", m.name, slug)
                })?;
                patch["group_id"] = json!(gid);
            }
            if !m.tags.is_empty() {
                patch["tags"] = json!(m.tags);
            }
            if !m.shares.is_empty() {
                let shares: Vec<Value> = m
                    .shares
                    .iter()
                    .map(|s| {
                        let login = s.user.trim().to_lowercase();
                        let uid = *out.users.get(&login).ok_or_else(|| {
                            anyhow::anyhow!(
                                "fixture machine {}: unknown share user {:?}",
                                m.name,
                                s.user
                            )
                        })?;
                        Ok(json!({ "user_id": uid, "access": s.access }))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                patch["shares"] = Value::Array(shares);
            }
            if let Some(n) = &m.notes {
                patch["notes"] = json!(n);
            }
            ok(
                router,
                "PATCH",
                &format!("/api/machines/{id}"),
                &owner,
                Some(patch),
            )
            .await?;
        }
        match m.state.as_str() {
            "running" => {}
            "stopped" => {
                let job = ok(
                    router,
                    "POST",
                    &format!("/api/machines/{id}/stop"),
                    &owner,
                    Some(json!({ "force": true })),
                )
                .await?;
                wait_job(st, &job["id"]).await?;
            }
            "hibernated" => {
                let job = ok(
                    router,
                    "POST",
                    &format!("/api/machines/{id}/hibernate"),
                    &owner,
                    None,
                )
                .await?;
                wait_job(st, &job["id"]).await?;
            }
            other => anyhow::bail!(
                "fixture machine {}: state {other:?} isn't supported (running, stopped, hibernated)",
                m.name
            ),
        }
        if let Some(n) = &m.network {
            ok(
                router,
                "PUT",
                &format!("/api/machines/{id}/network"),
                &owner,
                Some(n.clone()),
            )
            .await?;
        }
        if m.keep_running {
            ok(
                router,
                "PUT",
                &format!("/api/machines/{id}/keep-running"),
                &owner,
                Some(json!({ "keep_running": true })),
            )
            .await?;
        }
        let mid: Uuid = id.parse()?;
        if let Some(minutes) = m.idle_for_minutes {
            let since = db::now() - time::Duration::minutes(minutes as i64);
            sqlx::query(
                "UPDATE machines SET last_activity_at = $2, state_changed_at = $2 WHERE id = $1",
            )
            .bind(mid)
            .bind(since)
            .execute(&st.db)
            .await?;
            let floor = since - time::Duration::days(1);
            if st.lifecycle.idle_floor() > floor {
                st.lifecycle.set_idle_floor(floor);
            }
        }
        if m.imported {
            sqlx::query(
                "UPDATE machines SET imported = TRUE, os_variant = 'imported' WHERE id = $1",
            )
            .bind(mid)
            .execute(&st.db)
            .await?;
        }
        for rec in &m.recordings {
            let rec_id = Uuid::new_v4();
            let path = labd::api::recordings::recording_file_path(st, rec_id);
            let guac_bytes = sample_guac_recording(rec.duration_secs);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, &guac_bytes)?;
            let started_at = db::now() - time::Duration::minutes(rec.minutes_ago as i64);
            let ended_at = started_at + time::Duration::seconds(rec.duration_secs as i64);
            let row = ConsoleRecording {
                id: rec_id,
                machine_id: mid,
                machine_name: m.name.clone(),
                started_by: rec
                    .started_by
                    .as_deref()
                    .map_or_else(|| owner.clone(), |s| s.trim().to_lowercase()),
                started_at,
                ended_at: Some(ended_at),
                duration_secs: Some(rec.duration_secs),
                size_bytes: guac_bytes.len() as u64,
                protocol: rec.protocol,
                capped: rec.capped,
            };
            db::insert_recording(&st.db, &row, &path.to_string_lossy()).await?;
        }
        for viewer in &m.active_consoles {
            let guard = st
                .active_consoles
                .register(labd::console::LiveConsoleEntry {
                    session_id: Uuid::new_v4(),
                    machine_id: mid,
                    user_login: viewer.user.trim().to_lowercase(),
                    guacd_connection_id: format!("$e2e-{}", Uuid::new_v4()),
                    protocol: viewer.protocol,
                    read_only: viewer.read_only,
                    recording_id: None,
                    started_at: db::now(),
                });
            console_guards.push(guard);
        }
        out.machines.insert(m.name.clone(), mid);
    }

    if let Some(body) = &f.lifecycle {
        let who = admin
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("fixture lifecycle settings need an admin user"))?;
        ok(
            router,
            "PATCH",
            "/api/host/lifecycle",
            who,
            Some(body.clone()),
        )
        .await?;
    }

    if let Some(body) = &f.node_update_policy {
        let who = admin.as_deref().ok_or_else(|| {
            anyhow::anyhow!("fixture node_update_policy settings need an admin user")
        })?;
        ok(
            router,
            "PATCH",
            "/api/nodes/update-policy",
            who,
            Some(body.clone()),
        )
        .await?;
    }

    // Custom base images, made from fixture machines.
    for c in &f.custom_images {
        let creator = c.creator.trim().to_lowercase();
        let created_by = *out
            .users
            .get(&creator)
            .ok_or_else(|| anyhow::anyhow!("fixture custom image {}: unknown creator", c.name))?;
        let source = *out
            .machines
            .get(&c.machine)
            .ok_or_else(|| anyhow::anyhow!("fixture custom image {}: unknown machine", c.name))?;
        let m = db::get_machine(&st.db, source)
            .await?
            .ok_or_else(|| anyhow::anyhow!("fixture custom image {}: machine gone", c.name))?;
        let id = Uuid::new_v4();
        let boot_mode = c.boot_mode.unwrap_or(if m.iso_boot {
            BaseImageBootMode::Raw
        } else {
            BaseImageBootMode::Generalized
        });
        let catalog_id = if m.iso_boot {
            labd::images::CUSTOM_CATALOG_ID.to_owned()
        } else {
            m.os_variant.clone()
        };
        store::insert_image(
            &st.db,
            &ImageRecord {
                image: Image {
                    id,
                    catalog_id,
                    kind: ImageKind::Golden,
                    name: c.name.clone(),
                    path: st
                        .config
                        .data_dir
                        .join(format!("images/golden/custom-{id}.qcow2"))
                        .to_string_lossy()
                        .into_owned(),
                    state: ImageState::Ready,
                    size_bytes: Some(21 << 30),
                    sha256: None,
                    managed: true,
                    used_by: 0,
                    used_by_names: vec![],
                    job_id: None,
                    error: None,
                    created_at: db::now(),
                    custom: Some(CustomImageInfo {
                        description: c.description.clone(),
                        os: m.os,
                        created_by,
                        created_by_login: creator.clone(),
                        source_machine_id: source,
                        source_machine_name: m.name.clone(),
                        disk_gib: m.resources.disk_gib,
                        boot_mode,
                        hardware: m.hardware.clone(),
                    }),
                    custom_iso: None,
                    baked_packs: Vec::new(),
                    required_node_labels: c.required_node_labels.clone(),
                },
                source_url: None,
                built_from: None,
            },
        )
        .await?;
    }

    // Extra audit entries.
    for a in &f.audit {
        let user = match &a.actor {
            Some(l) => db::get_user_by_login(&st.db, &l.trim().to_lowercase()).await?,
            None => None,
        };
        let target = a.target.as_ref().map(|t| {
            out.machines
                .get(t)
                .map_or_else(|| t.clone(), std::string::ToString::to_string)
        });
        db::audit(
            &st.db,
            user.as_ref(),
            &a.action,
            &a.target_kind,
            target,
            a.detail.clone(),
        )
        .await?;
    }
    Ok((out, console_guards))
}

/// Build a valid, multi-frame `.guac` recording stream so `Guacamole.SessionRecording` in
/// E2E browser tests renders crisp frames and supports play/pause/scrubbing.
fn sample_guac_recording(duration_secs: u64) -> Vec<u8> {
    use lab_guac::{Instruction, LengthUnit};

    let dur_ms = duration_secs.max(2) * 1000;
    let t0 = 1_700_000_000_000u64;
    let t1 = t0 + dur_ms / 3;
    let t2 = t0 + (dur_ms * 2) / 3;
    let t3 = t0 + dur_ms;

    let instructions = [
        // 640x400 dark slate desktop background + top bar
        Instruction::new("size", ["0", "640", "400"]),
        Instruction::new("rect", ["0", "0", "0", "640", "400"]),
        Instruction::new("cfill", ["14", "0", "15", "23", "42", "255"]),
        Instruction::new("rect", ["0", "0", "0", "640", "32"]),
        Instruction::new("cfill", ["14", "0", "30", "41", "59", "255"]),
        Instruction::new("sync", [t0.to_string()]),
        // Frame 1: blue window appears
        Instruction::new("rect", ["0", "48", "64", "260", "180"]),
        Instruction::new("cfill", ["14", "0", "37", "99", "235", "255"]),
        Instruction::new("sync", [t1.to_string()]),
        // Frame 2: green status card appears
        Instruction::new("rect", ["0", "336", "64", "256", "180"]),
        Instruction::new("cfill", ["14", "0", "16", "185", "129", "255"]),
        Instruction::new("sync", [t2.to_string()]),
        // Frame 3: bottom progress bar
        Instruction::new("rect", ["0", "48", "276", "544", "64"]),
        Instruction::new("cfill", ["14", "0", "99", "102", "241", "255"]),
        Instruction::new("sync", [t3.to_string()]),
    ];

    let mut out = String::new();
    for instr in &instructions {
        instr.encode_into(&mut out, LengthUnit::CodePoints);
    }
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reset_drops_previous_test_databases_instead_of_leaking() {
        let dir = tempfile::tempdir().unwrap();
        let fixtures_dir = dir.path().join("fixtures");
        std::fs::create_dir_all(&fixtures_dir).unwrap();
        std::fs::write(fixtures_dir.join("minimal.json"), "{}").unwrap();

        let lab = FakeLab::new(Options {
            data_dir: dir.path().join("data"),
            fixtures_dir,
            job_delay_ms: Some(0),
        });

        let mut seen_db_names = Vec::new();
        for _ in 0..4 {
            lab.reset("minimal", Some(0)).await.unwrap();
            let current_name = lab
                .current
                .read()
                .unwrap()
                .as_ref()
                .unwrap()
                .test_db
                .name()
                .to_owned();
            // Every previously replaced DB must already have been dropped from PostgreSQL.
            if let Some(prev) = seen_db_names.last() {
                let pool = lab
                    .current
                    .read()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .state
                    .db
                    .clone();
                let still_exists: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)",
                )
                .bind(prev)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert!(
                    !still_exists,
                    "previous e2e reset database {prev} leaked in PostgreSQL"
                );
            }
            seen_db_names.push(current_name);
        }

        // Shutdown also drops the final DB cleanly.
        let last = seen_db_names.pop().unwrap();
        let probe = db::TestDb::create().await.unwrap();
        tokio::task::spawn_blocking(move || lab.shutdown())
            .await
            .unwrap();
        let last_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(&last)
                .fetch_one(&probe.pool)
                .await
                .unwrap();
        assert!(!last_exists, "final e2e database {last} leaked on shutdown");
    }

    #[test]
    fn all_web_e2e_fixtures_deserialize_cleanly() {
        let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/e2e/fixtures");
        let entries: Vec<_> = std::fs::read_dir(&fixtures_dir)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", fixtures_dir.display()))
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .collect();
        assert!(
            !entries.is_empty(),
            "expected at least one JSON fixture in {}",
            fixtures_dir.display()
        );
        for entry in entries {
            let path = entry.path();
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .expect("UTF-8 fixture stem");
            Fixture::load(&fixtures_dir, stem).unwrap_or_else(|e| {
                panic!(
                    "web/e2e/fixtures/{stem}.json failed to deserialize against e2e::Fixture: {e:#}"
                )
            });
        }
    }

    #[tokio::test]
    async fn reset_cleans_old_dirs_preserves_names_on_failure_and_uses_isolated_db_url() {
        let dir = tempfile::tempdir().unwrap();
        let fixtures_dir = dir.path().join("fixtures");
        std::fs::create_dir_all(&fixtures_dir).unwrap();
        std::fs::write(
            fixtures_dir.join("good.json"),
            r#"{"users":[{"login":"alice@example.com","name":"Alice","role":"admin"}]}"#,
        )
        .unwrap();
        // Fixture with a valid user and an invalid machine catalog OS so `seed()` fails.
        std::fs::write(
            fixtures_dir.join("broken.json"),
            r#"{
                "users":[{"login":"mallory@example.com","name":"Mallory","role":"admin"}],
                "machines":[{"name":"bad-vm","os":"nonexistent-catalog-id","owner":"mallory@example.com"}]
            }"#,
        )
        .unwrap();

        let data_dir = dir.path().join("data");
        let lab = FakeLab::new(Options {
            data_dir: data_dir.clone(),
            fixtures_dir,
            job_delay_ms: Some(0),
        });

        // 1st reset creates state-1 and binds config.database_url to the isolated TestDb URL.
        lab.reset("good", Some(0)).await.unwrap();
        {
            let cur = lab.current.read().unwrap();
            let cur = cur.as_ref().unwrap();
            assert_eq!(
                cur.state.config.database_url, cur.test_db.url,
                "config.database_url must match the isolated TestDb URL"
            );
            assert!(data_dir.join("state-1").is_dir());
        }
        assert_eq!(
            lab.names
                .read()
                .unwrap()
                .get("alice@example.com")
                .map(String::as_str),
            Some("Alice")
        );

        // 2nd reset replaces state-1 and deletes state-1 from disk.
        lab.reset("good", Some(0)).await.unwrap();
        assert!(
            !data_dir.join("state-1").exists(),
            "old state-1 directory must be removed after reset"
        );
        assert!(data_dir.join("state-2").is_dir());

        // 3rd reset fails during `seed()`: `self.names` must stay untouched and state-3 cleaned up.
        assert!(lab.reset("broken", Some(0)).await.is_err());
        assert_eq!(
            lab.names
                .read()
                .unwrap()
                .get("alice@example.com")
                .map(String::as_str),
            Some("Alice"),
            "failed reset must not clobber active fixture names"
        );
        assert!(
            !lab.names
                .read()
                .unwrap()
                .contains_key("mallory@example.com"),
            "failed reset must not leak new fixture names"
        );
        assert!(
            !data_dir.join("state-3").exists(),
            "failed reset must remove its temporary state directory"
        );

        tokio::task::spawn_blocking(move || lab.shutdown())
            .await
            .expect("shutdown blocking");
        assert!(
            !data_dir.join("state-2").exists(),
            "shutdown must remove the final state directory"
        );
    }

    #[tokio::test]
    async fn default_fixture_double_reset_cleans_pg_db_and_dirs_and_serves_identities() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/e2e/fixtures");
        let lab = FakeLab::new(Options {
            data_dir: data_dir.clone(),
            fixtures_dir,
            job_delay_ms: Some(0),
        });

        // 1st reset with real `default` fixture and `job_delay_ms = None`.
        let seeded1 = lab
            .reset("default", None)
            .await
            .expect("reset default fixture");
        assert_eq!(seeded1.fixture, "default");
        assert!(!seeded1.users.is_empty(), "default fixture seeds users");
        assert!(
            !seeded1.machines.is_empty(),
            "default fixture seeds machines"
        );

        let (db1_name, router1) = {
            let cur = labd::read_unpoison(&lab.current);
            let cur = cur.as_ref().expect("current state");
            assert_eq!(
                cur.state.config.database_url, cur.test_db.url,
                "DATABASE_URL isolation: config.database_url must match isolated TestDb URL"
            );
            assert!(
                !cur.state.config.database_url.ends_with("/testlab"),
                "e2e state must never share the ambient template DB URL"
            );
            assert!(data_dir.join("state-1").is_dir());
            (cur.test_db.name().to_owned(), cur.router.clone())
        };

        // Verify header and cookie identity resolution work on the seeded router.
        let admin_login = seeded1
            .users
            .keys()
            .next()
            .expect("seeded user login")
            .clone();
        let req_hdr = axum::http::Request::get("/api/me")
            .header(TEST_USER_HEADER, &admin_login)
            .body(axum::body::Body::empty())
            .expect("header req");
        let (st_hdr, _, me_hdr) = labd::test_support::send_raw(&router1, req_hdr).await;
        assert_eq!(st_hdr, axum::http::StatusCode::OK, "{me_hdr}");
        assert_eq!(me_hdr["login"], admin_login);

        let req_cookie = axum::http::Request::get("/api/me")
            .header(
                axum::http::header::COOKIE,
                format!("{TEST_USER_COOKIE}={admin_login}"),
            )
            .body(axum::body::Body::empty())
            .expect("cookie req");
        let (st_cookie, _, me_cookie) = labd::test_support::send_raw(&router1, req_cookie).await;
        assert_eq!(st_cookie, axum::http::StatusCode::OK, "{me_cookie}");
        assert_eq!(me_cookie["login"], admin_login);

        // 2nd reset cleans up the first PostgreSQL database AND `state-1` directory.
        let seeded2 = lab
            .reset("default", None)
            .await
            .expect("second reset default fixture");
        assert_eq!(seeded2.fixture, "default");
        assert!(
            !data_dir.join("state-1").exists(),
            "old state-1 dir must be removed on double-reset"
        );
        assert!(data_dir.join("state-2").is_dir());

        let (db2_name, pool2) = {
            let cur = labd::read_unpoison(&lab.current);
            let cur = cur.as_ref().expect("current state 2");
            assert_ne!(cur.test_db.name(), db1_name);
            (cur.test_db.name().to_owned(), cur.state.db.clone())
        };
        let db1_still_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(&db1_name)
                .fetch_one(&pool2)
                .await
                .expect("query pg_database");
        assert!(
            !db1_still_exists,
            "old default-fixture PG database {db1_name} leaked after double-reset"
        );

        let probe = db::TestDb::create().await.expect("probe test db");
        tokio::task::spawn_blocking(move || lab.shutdown())
            .await
            .expect("shutdown blocking");
        let db2_still_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(&db2_name)
                .fetch_one(&probe.pool)
                .await
                .expect("query pg_database after shutdown");
        assert!(
            !db2_still_exists,
            "final default-fixture PG database {db2_name} leaked after shutdown"
        );
        assert!(!data_dir.join("state-2").exists());
    }

    #[tokio::test]
    async fn custom_iso_fixture_seeds_isos_machines_media_and_raw_base_image() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/e2e/fixtures");
        let lab = FakeLab::new(Options {
            data_dir,
            fixtures_dir,
            job_delay_ms: Some(0),
        });

        let seeded = lab
            .reset("custom-iso", Some(0))
            .await
            .expect("reset custom-iso fixture");
        assert_eq!(seeded.fixture, "custom-iso");
        assert!(seeded.machines.contains_key("max-fedora"));
        assert!(seeded.machines.contains_key("ada-debian-gold"));

        let router = {
            let cur = labd::read_unpoison(&lab.current);
            cur.as_ref().expect("current state").router.clone()
        };

        let (st, imgs) = call(&router, "GET", "/api/images", "admin@example.com", None).await;
        assert_eq!(st, StatusCode::OK, "{imgs}");
        let arr = imgs.as_array().expect("images array");
        assert!(
            arr.iter().any(|i| i["name"] == "Fedora Workstation 42"
                && i["custom_iso"]["os"] == "linux"
                && i["used_by"] == 2),
            "expected seeded custom ISO with used_by == 2: {imgs}"
        );
        assert!(
            arr.iter()
                .any(|i| i["name"] == "Fedora 42 Lab Base" && i["custom"]["boot_mode"] == "raw"),
            "expected seeded raw custom base image: {imgs}"
        );

        let mid = seeded.machines["max-fedora"];
        let (st, m) = call(
            &router,
            "GET",
            &format!("/api/machines/{mid}"),
            "member@example.com",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{m}");
        assert_eq!(m["iso_boot"], true);
        assert_eq!(m["attached_media"].as_array().map(Vec::len), Some(1));
        assert_eq!(m["hardware"]["disk_bus"], "virtio");

        tokio::task::spawn_blocking(move || lab.shutdown())
            .await
            .expect("shutdown blocking");
    }

    #[tokio::test]
    async fn node_update_policy_and_releases_routes_work_in_e2e_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/e2e/fixtures");
        let lab = FakeLab::new(Options {
            data_dir,
            fixtures_dir,
            job_delay_ms: Some(0),
        });
        let _ = lab.reset("default", Some(0)).await.expect("reset default");
        let router = {
            let cur = labd::read_unpoison(&lab.current);
            cur.as_ref().expect("current state").router.clone()
        };

        let (st, overview) = call(
            &router,
            "GET",
            "/api/nodes/update-policy",
            "admin@example.com",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{overview}");
        assert_eq!(overview["policy"]["mode"], "manual");
        assert_eq!(
            overview["hosted_releases"].as_array().map(Vec::len),
            Some(0)
        );

        let (st, patched) = call(
            &router,
            "PATCH",
            "/api/nodes/update-policy",
            "admin@example.com",
            Some(json!({ "mode": "auto", "max_concurrent": 2 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{patched}");
        assert_eq!(patched["mode"], "auto");
        assert_eq!(patched["max_concurrent"], 2);

        let (st, node) = call(
            &router,
            "PATCH",
            "/api/nodes/local",
            "admin@example.com",
            Some(json!({ "update_policy": "pinned", "update_hold_reason": "Demo hold" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{node}");
        assert_eq!(node["update_policy"], "pinned");
        assert_eq!(node["update_hold_reason"], "Demo hold");

        let (st, rels) = call(
            &router,
            "GET",
            "/api/nodes/releases",
            "admin@example.com",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{rels}");
        assert!(rels.as_array().is_some());

        tokio::task::spawn_blocking(move || lab.shutdown())
            .await
            .expect("shutdown blocking");
    }
}
