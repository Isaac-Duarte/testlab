//! PostgreSQL 17 persistence layer.
//!
//! Runtime-checked queries only (no compile-time `query!` macros), so builds do not require
//! `DATABASE_URL`. Domain queries are split by table group and re-exported at `crate::db`
//! for ergonomic call sites.

pub mod archives;
pub mod audit;
pub mod groups;
pub mod instance;
pub mod jobs;
pub mod machines;
pub mod node_updates;
pub mod nodes;
pub mod recordings;
pub mod sessions;
pub mod settings;
pub mod snapshots;
pub mod tokens;
pub mod uploads;
pub mod users;
pub mod webhooks;

pub use archives::*;
pub use audit::*;
pub use groups::*;
pub use instance::*;
pub use jobs::*;
pub use machines::*;
pub use node_updates::*;
pub use nodes::*;
pub use recordings::*;
pub use sessions::*;
pub use settings::*;
pub use snapshots::*;
pub use tokens::*;
pub use uploads::*;
pub use users::*;

/// PostgreSQL transaction-scoped advisory lock key (`"TLADMIN\x01"`) serializing admin role
/// demotions and account disables so concurrent requests can never leave zero active admins.
pub(super) const ADMIN_ROLE_GUARD_LOCK: i64 = 0x544C_4144_4D49_4E01;

use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context as _;
use lab_core::{LabError, LabResult};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::postgres::{
    PgAdvisoryLock, PgAdvisoryLockGuard, PgAdvisoryLockKey, PgConnectOptions, PgPoolOptions,
};
use sqlx::{Connection as _, Either, PgConnection, PgPool};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
#[cfg(any(test, feature = "test-support"))]
use uuid::Uuid;

use crate::error::internal;

/// Shared PostgreSQL connection pool.
pub type Db = PgPool;

/// Embedded PostgreSQL schema migrations from `crates/labd/migrations`.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Default PostgreSQL connection URL when neither config nor environment specifies one.
pub const DEFAULT_DATABASE_URL: &str = "postgres://testlab:testlab@127.0.0.1:5432/testlab";

/// Session-level PostgreSQL advisory lock key (`'TESTLAB1'`) enforcing single-active `labd` (§4.3).
pub const LEADER_LOCK_KEY: i64 = 0x5445_5354_4C41_4231;

/// Default interval for the leader-lock keepalive & self-fencing probe.
pub const LEADER_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// Pool checkout wait and PostgreSQL `statement_timeout` applied to pool connections.
pub const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

/// PostgreSQL `lock_timeout` applied to pool connections so blocked DDL/row locks fail fast.
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// PostgreSQL `idle_in_transaction_session_timeout` applied to pool connections.
pub const IDLE_IN_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(60);

/// Upper bound on a single [`LeaderLock::verify_held`] keepalive round-trip before self-fencing.
const LEADER_VERIFY_TIMEOUT_MAX: Duration = Duration::from_secs(10);

/// Upper bound on [`LeaderLock::release`] during graceful shutdown.
const LEADER_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Parse PostgreSQL connection options from a `postgres://` URL without session statement/lock
/// timeouts (used for migrations and admin operations).
pub fn connect_options(database_url: &str) -> anyhow::Result<PgConnectOptions> {
    PgConnectOptions::from_str(database_url)
        .with_context(|| "invalid PostgreSQL database_url (expected postgres://...)")
}

/// Parse PostgreSQL connection options with `statement_timeout`, `lock_timeout`, and
/// `idle_in_transaction_session_timeout` configured for runtime query pool connections.
pub fn pool_connect_options(database_url: &str) -> anyhow::Result<PgConnectOptions> {
    let stmt_ms = ACQUIRE_TIMEOUT.as_millis().to_string();
    let lock_ms = LOCK_TIMEOUT.as_millis().to_string();
    let idle_ms = IDLE_IN_TRANSACTION_TIMEOUT.as_millis().to_string();
    Ok(connect_options(database_url)?.options([
        ("statement_timeout", stmt_ms),
        ("lock_timeout", lock_ms),
        ("idle_in_transaction_session_timeout", idle_ms),
    ]))
}

/// Open a PostgreSQL connection pool and run embedded migrations.
pub async fn open(database_url: &str) -> anyhow::Result<Db> {
    open_with_max_connections(database_url, 16).await
}

/// Open a PostgreSQL connection pool with an explicit `max_connections` cap and run migrations.
pub async fn open_with_max_connections(
    database_url: &str,
    max_connections: u32,
) -> anyhow::Result<Db> {
    // Run migrations on a connection without statement_timeout/lock_timeout so large DDL upgrades
    // are never aborted mid-migration, then open the runtime pool with bounded PG timeouts.
    let mig_opts = connect_options(database_url)?;
    let mut mig_conn = PgConnection::connect_with(&mig_opts)
        .await
        .context("failed to connect to PostgreSQL for migrations")?;
    MIGRATOR
        .run(&mut mig_conn)
        .await
        .context("failed to run PostgreSQL migrations")?;
    let _ = mig_conn.close().await;

    let opts = pool_connect_options(database_url)?;
    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(ACQUIRE_TIMEOUT)
        .connect_with(opts)
        .await
        .context("failed to connect to PostgreSQL")?;
    Ok(pool)
}

/// Dedicated session-level PostgreSQL advisory lock proving this `labd` is the sole active
/// controller for the database (§1.2, §4.3).
///
/// Held on a dedicated `PgConnection` outside the query pool so pool connection recycling can
/// never silently release the lock.
pub struct LeaderLock {
    guard: PgAdvisoryLockGuard<PgConnection>,
}

impl LeaderLock {
    /// Open a dedicated connection and attempt a non-blocking acquisition of [`LEADER_LOCK_KEY`].
    ///
    /// Fails immediately with an actionable message if another `labd` already holds the database.
    pub async fn acquire(database_url: &str) -> anyhow::Result<Self> {
        let opts = connect_options(database_url)?.options([
            (
                "statement_timeout",
                LEADER_VERIFY_TIMEOUT_MAX.as_millis().to_string(),
            ),
            (
                "lock_timeout",
                LEADER_RELEASE_TIMEOUT.as_millis().to_string(),
            ),
        ]);
        let conn = tokio::time::timeout(ACQUIRE_TIMEOUT, PgConnection::connect_with(&opts))
            .await
            .context("timed out opening dedicated leader-lock PostgreSQL connection")?
            .context("failed to open dedicated leader-lock PostgreSQL connection")?;
        let lock = PgAdvisoryLock::with_key(PgAdvisoryLockKey::BigInt(LEADER_LOCK_KEY));
        match tokio::time::timeout(ACQUIRE_TIMEOUT, lock.try_acquire(conn))
            .await
            .context("timed out executing pg_try_advisory_lock for labd leader guard")?
            .context("failed to execute pg_try_advisory_lock for labd leader guard")?
        {
            Either::Left(guard) => Ok(Self { guard }),
            Either::Right(conn) => {
                let _ = tokio::time::timeout(LEADER_RELEASE_TIMEOUT, conn.close()).await;
                anyhow::bail!(
                    "another labd instance already holds the PostgreSQL leader lock (key 0x{LEADER_LOCK_KEY:016X}); stop the other instance before starting labd"
                );
            }
        }
    }

    /// Explicitly verify that our dedicated connection is alive and still holds [`LEADER_LOCK_KEY`].
    pub async fn verify_held(&mut self) -> anyhow::Result<bool> {
        let alive: i32 = sqlx::query_scalar("SELECT 1")
            .fetch_one(self.guard.as_mut())
            .await
            .context("leader-lock keepalive SELECT 1 failed")?;
        if alive != 1 {
            return Ok(false);
        }
        let held: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_locks
                 WHERE pid = pg_backend_pid()
                   AND locktype = 'advisory'
                   AND objsubid = 1
                   AND granted
                   AND ((classid::bigint << 32) | objid::bigint) = $1
             )",
        )
        .bind(LEADER_LOCK_KEY)
        .fetch_one(self.guard.as_mut())
        .await
        .context("leader-lock pg_locks verification failed")?;
        Ok(held)
    }

    /// Release the advisory lock immediately and close the dedicated connection.
    pub async fn release(self) -> anyhow::Result<()> {
        let conn = self.guard.release_now().await?;
        conn.close().await?;
        Ok(())
    }

    /// Spawn the background keepalive + self-fencing loop inside `tracker`.
    ///
    /// Periodically runs `SELECT 1` and verifies [`LEADER_LOCK_KEY`] in `pg_locks`. If the
    /// dedicated connection drops or the lock is lost, sets the returned `fenced` flag and
    /// immediately cancels `shutdown` so `labd` drains and exits without risking split-brain.
    pub fn spawn_keepalive(
        mut self,
        shutdown: CancellationToken,
        tracker: &TaskTracker,
        interval: Duration,
    ) -> Arc<AtomicBool> {
        let fenced = Arc::new(AtomicBool::new(false));
        let fenced_out = fenced.clone();
        let verify_timeout = interval.min(LEADER_VERIFY_TIMEOUT_MAX);
        tracker.spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await; // consume immediate initial tick
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => {
                        match tokio::time::timeout(LEADER_RELEASE_TIMEOUT, self.release()).await {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                tracing::debug!(error = %e, "leader lock release on shutdown returned error");
                            }
                            Err(_) => {
                                tracing::warn!(
                                    timeout_secs = LEADER_RELEASE_TIMEOUT.as_secs(),
                                    "timed out releasing PostgreSQL leader lock on shutdown"
                                );
                            }
                        }
                        break;
                    }
                    _ = tick.tick() => {
                        match tokio::time::timeout(verify_timeout, self.verify_held()).await {
                            Ok(Ok(true)) => {}
                            Ok(Ok(false)) => {
                                tracing::error!(
                                    lock_key = format_args!("0x{LEADER_LOCK_KEY:016X}"),
                                    "PostgreSQL leader advisory lock was lost; self-fencing and shutting down immediately"
                                );
                                fenced.store(true, Ordering::SeqCst);
                                shutdown.cancel();
                                break;
                            }
                            Ok(Err(e)) => {
                                tracing::error!(
                                    error = %e,
                                    "PostgreSQL leader-lock keepalive failed; self-fencing and shutting down immediately"
                                );
                                fenced.store(true, Ordering::SeqCst);
                                shutdown.cancel();
                                break;
                            }
                            Err(_) => {
                                tracing::error!(
                                    timeout_ms = verify_timeout.as_millis(),
                                    "PostgreSQL leader-lock keepalive timed out; self-fencing and shutting down immediately"
                                );
                                fenced.store(true, Ordering::SeqCst);
                                shutdown.cancel();
                                break;
                            }
                        }
                    }
                }
            }
        });
        fenced_out
    }
}

// ---------- isolated per-test PostgreSQL harness ----------

/// Default PostgreSQL test server URL (Unix socket inside sandbox, no network needed).
pub const DEFAULT_TEST_DATABASE_URL: &str =
    "postgres://testlab:testlab@localhost/testlab?host=/tmp/testlab-pg-sock";

/// Resolve the base PostgreSQL URL used by tests (`TEST_DATABASE_URL` -> `DATABASE_URL` ->
/// [`DEFAULT_TEST_DATABASE_URL`]).
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_TEST_DATABASE_URL.to_owned())
}

/// Replace the database name segment in a PostgreSQL URL while preserving host/port/query params.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn replace_database_in_url(base_url: &str, db_name: &str) -> String {
    let (without_query, query) = match base_url.split_once('?') {
        Some((head, q)) => (head, Some(q)),
        None => (base_url, None),
    };
    let head = match without_query.rfind('/') {
        Some(idx) => format!("{}/{db_name}", &without_query[..idx]),
        None => format!("{without_query}/{db_name}"),
    };
    match query {
        Some(q) => format!("{head}?{q}"),
        None => head,
    }
}

/// RAII handle to an isolated temporary PostgreSQL database cloned from a shared migrated template DB.
///
/// Drops the database synchronously on drop via a dedicated persistent-connection cleanup thread
/// (`DROP DATABASE IF EXISTS ... WITH (FORCE)`) so parallel test suites never leak `tmpfs` space
/// or PostgreSQL databases across runs.
#[cfg(any(test, feature = "test-support"))]
pub struct TestDb {
    pub pool: Db,
    pub url: String,
    db_name: String,
    base_url: String,
}

#[cfg(any(test, feature = "test-support"))]
impl std::ops::Deref for TestDb {
    type Target = Db;
    fn deref(&self) -> &Db {
        &self.pool
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestDb {
    fn drop(&mut self) {
        test_db_runtime::drop_sync(self.base_url.clone(), self.db_name.clone());
    }
}

#[cfg(any(test, feature = "test-support"))]
impl TestDb {
    /// Create a fresh isolated PostgreSQL database (cloned from a migrated template DB) and seed
    /// the local `"local"` node row.
    pub async fn create() -> anyhow::Result<Self> {
        let base_url = test_database_url();
        let template_name = test_db_runtime::ensure_template(&base_url).await?;
        let db_name = format!(
            "tl_test_{}",
            Uuid::new_v4().simple().to_string().get(..16).unwrap_or("0")
        );
        test_db_runtime::clone_from_template(&base_url, &template_name, &db_name).await?;
        let url = replace_database_in_url(&base_url, &db_name);
        let opts = pool_connect_options(&url)?;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect_with(opts)
            .await
            .with_context(|| format!("failed to connect to isolated test DB {db_name}"))?;
        Ok(Self {
            pool,
            url,
            db_name,
            base_url,
        })
    }

    /// Database name inside the PostgreSQL test server.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.db_name
    }
}

#[cfg(any(test, feature = "test-support"))]
mod test_db_runtime {
    use std::sync::{OnceLock, mpsc};
    use std::time::Duration;

    use anyhow::Context as _;
    use sha2::{Digest as _, Sha256};
    use sqlx::postgres::PgPoolOptions;
    use sqlx::{AssertSqlSafe, Connection as _, PgConnection};

    use super::{ACQUIRE_TIMEOUT, MIGRATOR, connect_options, replace_database_in_url};

    /// Cross-process PostgreSQL advisory lock key (`"TESTTPL1"`) serializing shared template
    /// database creation and `CREATE DATABASE ... WITH TEMPLATE` cloning across parallel test
    /// binaries (PostgreSQL returns 55006 `object_in_use` if two sessions clone the same template
    /// concurrently).
    const TEMPLATE_ADVISORY_LOCK_KEY: i64 = 0x5445_5354_5450_4C31;

    type DropRequest = (String, String, mpsc::SyncSender<()>);

    static TEMPLATE_NAME: OnceLock<String> = OnceLock::new();
    static TEMPLATE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    static CLEANUP_TX: OnceLock<mpsc::Sender<DropRequest>> = OnceLock::new();

    fn template_mutex() -> &'static tokio::sync::Mutex<()> {
        TEMPLATE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    pub(super) fn deterministic_template_name() -> String {
        let mut h = Sha256::new();
        for m in MIGRATOR.iter() {
            h.update(m.version.to_be_bytes());
            h.update(m.description.as_bytes());
            h.update(&m.checksum);
        }
        let digest = hex::encode(h.finalize());
        format!("tl_tpl_{}", digest.get(..12).unwrap_or("0"))
    }

    pub(super) async fn ensure_template(base_url: &str) -> anyhow::Result<String> {
        if let Some(name) = TEMPLATE_NAME.get() {
            return Ok(name.clone());
        }
        let _guard = template_mutex().lock().await;
        if let Some(name) = TEMPLATE_NAME.get() {
            return Ok(name.clone());
        }
        let tpl = deterministic_template_name();
        let opts = connect_options(base_url)?;
        let mut admin = PgConnection::connect_with(&opts)
            .await
            .with_context(|| format!("failed to connect to PostgreSQL test server ({base_url}); start it with `just test-db`"))?;
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(TEMPLATE_ADVISORY_LOCK_KEY)
            .execute(&mut admin)
            .await
            .context("failed to acquire template DB advisory lock")?;

        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(&tpl)
                .fetch_one(&mut admin)
                .await
                .context("failed to check for existing template database")?;

        if !exists {
            let create_tpl_sql = format!("CREATE DATABASE \"{tpl}\"");
            sqlx::query(AssertSqlSafe(create_tpl_sql))
                .execute(&mut admin)
                .await
                .with_context(|| format!("failed to create template database {tpl}"))?;

            let tpl_url = replace_database_in_url(base_url, &tpl);
            let tpl_opts = connect_options(&tpl_url)?;
            let tpl_pool = PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(ACQUIRE_TIMEOUT)
                .connect_with(tpl_opts)
                .await?;
            MIGRATOR
                .run(&tpl_pool)
                .await
                .context("failed to run migrations on template database")?;
            tpl_pool.close().await;
        }

        // Closing `admin` releases `TEMPLATE_ADVISORY_LOCK_KEY`.
        admin.close().await?;
        let _ = TEMPLATE_NAME.set(tpl.clone());
        Ok(tpl)
    }

    pub(super) async fn clone_from_template(
        base_url: &str,
        template_name: &str,
        db_name: &str,
    ) -> anyhow::Result<()> {
        let _guard = template_mutex().lock().await;
        let opts = connect_options(base_url)?;
        let mut admin = PgConnection::connect_with(&opts).await?;
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(TEMPLATE_ADVISORY_LOCK_KEY)
            .execute(&mut admin)
            .await
            .context("failed to acquire template clone advisory lock")?;
        let clone_sql = format!("CREATE DATABASE \"{db_name}\" WITH TEMPLATE \"{template_name}\"");
        let res = sqlx::query(AssertSqlSafe(clone_sql))
            .execute(&mut admin)
            .await
            .with_context(|| format!("failed to clone test DB {db_name} from {template_name}"));
        let _ = admin.close().await;
        res?;
        Ok(())
    }

    /// Synchronously drop `db_name` over a persistent admin connection on the GC thread so no
    /// temporary test database is ever leaked when a test binary exits.
    pub(super) fn drop_sync(base_url: String, db_name: String) {
        let tx = CLEANUP_TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<DropRequest>();
            let _ = std::thread::Builder::new()
                .name("labd-test-db-gc".into())
                .spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    let mut cached: Option<(String, PgConnection)> = None;
                    while let Ok((url, name, done)) = rx.recv() {
                        rt.block_on(async {
                            let drop_sql =
                                format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)");
                            // Try the persistent admin connection first; reconnect once on error.
                            let mut dropped = false;
                            if let Some((ref cached_url, ref mut conn)) = cached {
                                if cached_url == &url
                                    && sqlx::query(AssertSqlSafe(drop_sql.clone()))
                                        .execute(conn)
                                        .await
                                        .is_ok()
                                {
                                    dropped = true;
                                } else if let Some((_, old)) = cached.take() {
                                    let _ = old.close().await;
                                }
                            }
                            if !dropped
                                && let Ok(opts) = connect_options(&url)
                                && let Ok(mut conn) = PgConnection::connect_with(&opts).await
                            {
                                if sqlx::query(AssertSqlSafe(drop_sql))
                                    .execute(&mut conn)
                                    .await
                                    .is_ok()
                                {
                                    cached = Some((url, conn));
                                } else {
                                    let _ = conn.close().await;
                                }
                            }
                        });
                        let _ = done.send(());
                    }
                    if let Some((_, conn)) = cached {
                        rt.block_on(async {
                            let _ = conn.close().await;
                        });
                    }
                });
            tx
        });
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        if tx.send((base_url, db_name, done_tx)).is_ok() {
            let _ = done_rx.recv_timeout(Duration::from_secs(10));
        }
    }
}

// ---------- encoding helpers ----------

pub(super) trait DbExt<T> {
    fn db(self) -> LabResult<T>;
}

impl<T> DbExt<T> for Result<T, sqlx::Error> {
    fn db(self) -> LabResult<T> {
        self.map_err(internal)
    }
}

pub(crate) fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
}

pub(crate) fn is_foreign_key_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_foreign_key_violation())
}

/// Encode a unit enum to its serde (`snake_case`) name.
pub fn enc<T: Serialize>(v: &T) -> LabResult<String> {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => Ok(s),
        Ok(other) => Err(LabError::Other(
            format!("expected a unit enum string, got {other:?}").into(),
        )),
        Err(e) => Err(internal(e)),
    }
}

pub(crate) fn dec<T: DeserializeOwned>(s: &str) -> LabResult<T> {
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .map_err(|e| LabError::Other(format!("bad enum value {s:?} in database: {e}").into()))
}

/// Fixed-width UTC RFC 3339 timestamp (microseconds) for display, audit metadata, and filenames.
pub fn fmt_ts(t: OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.microsecond()
    )
}

/// Current UTC time truncated to microseconds so stored values round-trip identically.
pub fn now() -> OffsetDateTime {
    let t = OffsetDateTime::now_utc();
    t.replace_nanosecond(t.microsecond() * 1000).unwrap_or(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::{JobKind, JobState, MachineState, OsFamily, ProviderKind, Role};

    #[test]
    fn enums_round_trip() {
        for s in [
            MachineState::Creating,
            MachineState::Running,
            MachineState::Error,
        ] {
            assert_eq!(dec::<MachineState>(&enc(&s).unwrap()).unwrap(), s);
        }
        assert_eq!(enc(&OsFamily::MacOs).unwrap(), "mac_os");
        assert_eq!(enc(&ProviderKind::Libvirt).unwrap(), "libvirt");
        assert_eq!(enc(&JobKind::CreateMachine).unwrap(), "create_machine");
        assert_eq!(enc(&JobState::Running).unwrap(), "running");
        assert_eq!(enc(&Role::Admin).unwrap(), "admin");
        // Non-string values return a typed error instead of panicking.
        assert!(enc(&42u32).is_err());
    }

    #[tokio::test]
    async fn touch_token_last_used_debounces_within_60_seconds() {
        let tdb = TestDb::create().await.unwrap();
        let (u, _) = upsert_user(&tdb, "alice@example.com", "alice")
            .await
            .unwrap();
        let (tok, _) = create_token(
            &tdb,
            u.id,
            "debounce-test",
            &[lab_core::TokenScope::Read],
            None,
            None,
        )
        .await
        .unwrap();

        assert!(
            touch_token_last_used(&tdb, tok.id).await.unwrap(),
            "first touch should update last_used_at"
        );
        assert!(
            !touch_token_last_used(&tdb, tok.id).await.unwrap(),
            "second touch within 60s should be debounced"
        );
    }

    #[test]
    fn timestamps_round_trip_and_sort() {
        let t = now();
        let parsed =
            OffsetDateTime::parse(&fmt_ts(t), &time::format_description::well_known::Rfc3339)
                .unwrap();
        assert_eq!(parsed, t);
        let a = fmt_ts(t);
        let b = fmt_ts(t + time::Duration::milliseconds(1));
        assert_eq!(a.len(), b.len());
        assert!(a < b);
    }

    #[tokio::test]
    async fn instance_id_is_created_once_and_stable() {
        let tdb = TestDb::create().await.unwrap();
        let first = instance_id(&tdb).await.unwrap();
        assert!(Uuid::parse_str(&first).is_ok(), "{first}");
        assert_eq!(instance_id(&tdb).await.unwrap(), first);
        // Reopening the same database preserves the id; another database gets another id.
        let reopened = open_with_max_connections(&tdb.url, 2).await.unwrap();
        assert_eq!(instance_id(&reopened).await.unwrap(), first);
        reopened.close().await;
        let other = TestDb::create().await.unwrap();
        assert_ne!(instance_id(&other).await.unwrap(), first);
    }

    #[tokio::test]
    async fn leader_advisory_lock_blocks_second_instance_and_self_fences_on_loss() {
        let tdb = TestDb::create().await.unwrap();
        let mut lock1 = LeaderLock::acquire(&tdb.url).await.unwrap();
        assert!(lock1.verify_held().await.unwrap());

        // A second labd pointing at the same database must fail immediately.
        let err = LeaderLock::acquire(&tdb.url).await.err().unwrap();
        assert!(
            err.to_string().contains("leader lock"),
            "unexpected error: {err}"
        );

        // Releasing allows a subsequent acquisition to succeed.
        lock1.release().await.unwrap();
        let lock2 = LeaderLock::acquire(&tdb.url).await.unwrap();

        // Keepalive runs cleanly and releases on graceful shutdown.
        let shutdown = CancellationToken::new();
        let tracker = TaskTracker::new();
        let fenced = lock2.spawn_keepalive(shutdown.clone(), &tracker, Duration::from_millis(50));
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!fenced.load(Ordering::SeqCst));
        assert!(!shutdown.is_cancelled());
        shutdown.cancel();
        tracker.close();
        tracker.wait().await;
        assert!(!fenced.load(Ordering::SeqCst));

        // After shutdown released the lock, another instance can acquire it cleanly.
        let lock3 = LeaderLock::acquire(&tdb.url).await.unwrap();
        lock3.release().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_first_user_upsert_grants_exactly_one_admin() {
        let tdb = TestDb::create().await.unwrap();
        let mut handles = Vec::new();
        for i in 0..12 {
            let pool = tdb.pool.clone();
            handles.push(tokio::spawn(async move {
                upsert_user(&pool, &format!("user{i}@example.com"), &format!("User {i}"))
                    .await
                    .unwrap()
            }));
        }
        let mut admins = 0usize;
        let mut created = 0usize;
        for h in handles {
            let (u, is_new) = h.await.unwrap();
            if u.role == Role::Admin {
                admins += 1;
            }
            if is_new {
                created += 1;
            }
        }
        assert_eq!(created, 12);
        assert_eq!(
            admins, 1,
            "advisory xact lock must guarantee exactly 1 first admin"
        );
        assert_eq!(count_admins(&tdb).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn node_crud_and_atomic_join_token_claim() {
        let tdb = TestDb::create().await.unwrap();
        let (admin, _) = upsert_user(&tdb, "admin@example.com", "Admin")
            .await
            .unwrap();

        let (tok, raw_join) = create_join_token(
            &tdb,
            admin.id,
            Some("KVM Worker 1"),
            Some(ProviderKind::Libvirt),
            900,
        )
        .await
        .unwrap();
        assert!(raw_join.starts_with(JOIN_TOKEN_PREFIX));
        assert_eq!(list_join_tokens(&tdb).await.unwrap().len(), 1);

        // Wrong provider pin is rejected and leaves token unused (rolled back).
        let wrong_prov = claim_join_token_and_register_node(
            &tdb,
            &raw_join,
            "mac-1",
            "Mac 1",
            ProviderKind::Tart,
            "aarch64",
            8192,
            Some(1),
        )
        .await;
        assert!(wrong_prov.is_err());

        // Matching provider claims atomically, inserts node, and links used_by_node_id.
        let (node, node_secret) = claim_join_token_and_register_node(
            &tdb,
            &raw_join,
            "kvm-1",
            "",
            ProviderKind::Libvirt,
            "x86_64",
            4096,
            None,
        )
        .await
        .unwrap();
        assert_eq!(node.id, "kvm-1");
        assert_eq!(node.name, "KVM Worker 1");
        assert!(node_secret.starts_with(crate::api::nodes::NODE_TOKEN_PREFIX));

        // Replay of the same join token fails.
        let replay = claim_join_token_and_register_node(
            &tdb,
            &raw_join,
            "kvm-2",
            "KVM 2",
            ProviderKind::Libvirt,
            "x86_64",
            4096,
            None,
        )
        .await;
        assert!(replay.is_err());

        // Verify used_by_node_id was persisted.
        let tokens = list_join_tokens(&tdb).await.unwrap();
        assert_eq!(tokens[0].id, tok.id);
        assert!(tokens[0].used_at.is_some());
        assert_eq!(tokens[0].used_by_node_id.as_deref(), Some("kvm-1"));

        // Settings update & lookup by token prefix work.
        let found = find_node_by_token_prefix(&tdb, &node.token_prefix)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.id, "kvm-1");

        let updated = update_node_settings(
            &tdb,
            "kvm-1",
            Some("KVM Primary"),
            Some(true),
            Some(false),
            Some(8192),
            Some(Some(4)),
            Some(&["gpu".into(), "nvme".into()]),
            Some(lab_core::NodeUpdateOverride::Pinned),
            Some(Some("Soak test")),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(updated.name, "KVM Primary");
        assert!(updated.draining);
        assert!(!updated.schedulable);
        assert_eq!(updated.memory_reserve_mib, 8192);
        assert_eq!(updated.max_vms, Some(4));
        assert_eq!(updated.labels, vec!["gpu", "nvme"]);
        assert_eq!(updated.update_policy, lab_core::NodeUpdateOverride::Pinned);
        assert_eq!(updated.update_hold_reason.as_deref(), Some("Soak test"));

        assert!(delete_node(&tdb, "kvm-1").await.unwrap());
        assert!(get_node(&tdb, "kvm-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_db_drop_removes_database_synchronously() {
        let tdb = TestDb::create().await.unwrap();
        let name = tdb.name().to_owned();
        let base_url = test_database_url();
        drop(tdb);

        let opts = connect_options(&base_url).unwrap();
        let mut admin = PgConnection::connect_with(&opts).await.unwrap();
        let still_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(&name)
                .fetch_one(&mut admin)
                .await
                .unwrap();
        let tpl_name = test_db_runtime::deterministic_template_name();
        let tpl_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pg_database WHERE datname = $1")
                .bind(&tpl_name)
                .fetch_one(&mut admin)
                .await
                .unwrap();
        let _ = admin.close().await;
        assert!(
            !still_exists,
            "TestDb::drop must synchronously drop {name} before returning"
        );
        assert_eq!(
            tpl_count, 1,
            "shared hash-keyed template database {tpl_name} should exist"
        );
    }

    #[tokio::test]
    async fn migration_0003_converts_pre_0003_rows_losslessly_to_native_pg_types() {
        use std::borrow::Cow;

        use lab_core::{
            ConsoleProtocol, HealthState, ImageKind, ImageState, InvitePurpose, NetworkMode,
            PackManifest, TokenScope, UploadPurpose,
        };
        use sqlx::AssertSqlSafe;
        use sqlx::migrate::Migrator;

        struct RawDbGuard {
            base_url: String,
            db_name: String,
        }
        impl Drop for RawDbGuard {
            fn drop(&mut self) {
                test_db_runtime::drop_sync(self.base_url.clone(), self.db_name.clone());
            }
        }

        let base_url = test_database_url();
        let db_name = format!(
            "tl_mig3_{}",
            Uuid::new_v4().simple().to_string().get(..16).unwrap_or("0")
        );
        let _guard = RawDbGuard {
            base_url: base_url.clone(),
            db_name: db_name.clone(),
        };

        let mut admin = PgConnection::connect_with(&connect_options(&base_url).unwrap())
            .await
            .unwrap();
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{db_name}\"")))
            .execute(&mut admin)
            .await
            .unwrap();
        admin.close().await.unwrap();

        let url = replace_database_in_url(&base_url, &db_name);
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect_with(connect_options(&url).unwrap())
            .await
            .unwrap();

        // 1. Apply ONLY pre-0003 migrations (0001 + 0002) using sqlx's real migrator.
        let pre_0003 = Migrator {
            migrations: Cow::Owned(MIGRATOR.iter().filter(|m| m.version < 3).cloned().collect()),
            ignore_missing: MIGRATOR.ignore_missing,
            locking: MIGRATOR.locking,
            no_tx: MIGRATOR.no_tx,
            create_schemas: MIGRATOR.create_schemas.clone(),
            table_name: MIGRATOR.table_name.clone(),
        };
        assert_eq!(pre_0003.migrations.len(), 2);
        pre_0003.run(&pool).await.unwrap();

        // 2. Seed pre-0003 TEXT rows across every table (including nullable + empty-string edge cases).
        let t0 = now();
        let t1 = t0 + time::Duration::hours(1);
        let t2 = t0 + time::Duration::hours(24);
        let t0_s = fmt_ts(t0);
        let t1_s = fmt_ts(t1);
        let t2_s = fmt_ts(t2);

        let user_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let invite_id = Uuid::new_v4();
        let recovery_id = Uuid::new_v4();
        let token_id = Uuid::new_v4();
        let join_token_id = Uuid::new_v4();
        let machine_id = Uuid::new_v4();
        let parent_machine_id = Uuid::new_v4();
        let recording_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let instance_uuid = Uuid::new_v4();
        let iso_image_id = Uuid::new_v4();
        let golden_image_id = Uuid::new_v4();
        let upload_id = Uuid::new_v4();
        let pack_id = Uuid::new_v4();
        let profile_id = Uuid::new_v4();
        let artifact_id = Uuid::new_v4();
        let runbook_id = Uuid::new_v4();

        let sb = crate::secrets::SecretBox::ephemeral();
        let guest_pw_sealed = sb
            .seal(
                &crate::secrets::guest_password_purpose(&machine_id.to_string()),
                "s3cr3t-guest-pw",
            )
            .unwrap();
        let pack_manifest = PackManifest::from_toml(include_str!(
            "../../../../docs/examples/endpoint-agent.pack.toml"
        ))
        .unwrap();
        let pack_manifest_json = serde_json::to_string(&pack_manifest).unwrap();
        let runbook_manifest_json = serde_json::json!({
            "schema_version": 1,
            "slug": "diag-check",
            "name": "Diagnostics"
        })
        .to_string();

        sqlx::query(
            "INSERT INTO users (id, login, display_name, role, quota_max_vcpus, quota_max_memory_mib,
                                quota_max_disk_gib, quota_max_running, disabled_at, created_at, last_seen_at)
             VALUES ($1, 'alice@example.com', 'Alice', 'admin', 16, 32768, 400, 3, '', $2, $3)",
        )
        .bind(user_id.to_string())
        .bind(&t0_s)
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO user_sessions (id, user_id, token_hash, created_at, expires_at, last_seen_at, revoked_at)
             VALUES ($1, $2, 'sess_hash_1', $3, $4, $3, NULL)",
        )
        .bind(session_id.to_string())
        .bind(user_id.to_string())
        .bind(&t0_s)
        .bind(&t2_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO user_invites (id, email, role, purpose, token_hash, created_by, expires_at, used_at, created_at)
             VALUES ($1, 'bob@example.com', 'member', 'invite', 'inv_hash_1', $2, $3, NULL, $4)",
        )
        .bind(invite_id.to_string())
        .bind(user_id.to_string())
        .bind(&t2_s)
        .bind(&t0_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO user_totp_recovery_codes (id, user_id, code_hash, used_at, created_at)
             VALUES ($1, $2, 'rec_hash_1', NULL, $3)",
        )
        .bind(recovery_id.to_string())
        .bind(user_id.to_string())
        .bind(&t0_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO api_tokens (id, user_id, name, token_prefix, token_hash, scopes, created_at, expires_at, last_used_at, revoked_at)
             VALUES ($1, $2, 'ci-token', 'lab_12345678', 'tok_hash_1', '[\"lab:read\",\"lab:vm\"]', $3, $4, $5, NULL)",
        )
        .bind(token_id.to_string())
        .bind(user_id.to_string())
        .bind(&t0_s)
        .bind(&t2_s)
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("INSERT INTO user_tours (user_id, tour, seen_at) VALUES ($1, 'welcome', $2)")
            .bind(user_id.to_string())
            .bind(&t1_s)
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO nodes (id, name, provider, arch, token_prefix, token_hash, labels_json, capabilities_json, last_seen_at, created_at)
             VALUES ('kvm-1', 'KVM One', 'libvirt', 'x86_64', 'labnode_11223344', 'node_hash_1',
                     '[\"gpu\",\"nvme\"]', '{\"live_snapshots\":true,\"hibernate\":true}', $1, $2)",
        )
        .bind(&t1_s)
        .bind(&t0_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO node_join_tokens (id, token_prefix, token_hash, created_by, created_at, expires_at, used_at, used_by_node_id)
             VALUES ($1, 'labjoin_aabbccdd', 'join_hash_1', $2, $3, $4, $5, 'kvm-1')",
        )
        .bind(join_token_id.to_string())
        .bind(user_id.to_string())
        .bind(&t0_s)
        .bind(&t2_s)
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO machines (id, name, owner_id, os, os_variant, provider, node_id, backend_ref,
                                   state, vcpus, memory_mib, disk_gib, created_at, expires_at,
                                   state_changed_at, last_activity_at, expires_set_at, expiry_warned_at,
                                   network_condition, forked_from_machine_id)
             VALUES ($1, 'win-lab', $2, 'windows', 'win11-24h2', 'libvirt', 'kvm-1', 'tl-win-lab',
                     'running', 4, 8192, 80, $3, $4, $5, $5, $3, NULL, '{\"mode\":\"offline\"}', $6)",
        )
        .bind(machine_id.to_string())
        .bind(user_id.to_string())
        .bind(&t0_s)
        .bind(&t2_s)
        .bind(&t1_s)
        .bind(parent_machine_id.to_string())
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO images (id, catalog_id, kind, name, path, managed, state, created_at, baked_packs_json)
             VALUES ($1, 'win11-24h2', 'iso', 'Win11 ISO', '/var/lib/labd/iso/win11.iso', TRUE, 'ready', $2, '[]'::jsonb)",
        )
        .bind(iso_image_id.to_string())
        .bind(&t0_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO images (id, catalog_id, kind, name, path, managed, state, built_from, job_id, created_at, created_by, source_machine_id, baked_packs_json)
             VALUES ($1, 'win11-24h2', 'golden', 'Win11 Golden', '/var/lib/labd/golden/win11.qcow2', TRUE, 'ready', $2, $3, $4, $5, '', '[]'::jsonb)",
        )
        .bind(golden_image_id.to_string())
        .bind(iso_image_id.to_string())
        .bind(job_id.to_string())
        .bind(&t1_s)
        .bind(user_id.to_string())
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("INSERT INTO image_build_inputs (image_id, source_image_id) VALUES ($1, $2)")
            .bind(golden_image_id.to_string())
            .bind(iso_image_id.to_string())
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO machine_guest (machine_id, image_id, hostname, username, password, password_sealed, seed_path, created_at)
             VALUES ($1, $2, 'TL-WINLAB', 'lab', $3, TRUE, '/var/lib/labd/seeds/tl-win-lab.iso', $4)",
        )
        .bind(machine_id.to_string())
        .bind(golden_image_id.to_string())
        .bind(&guest_pw_sealed)
        .bind(&t0_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO snapshot_meta (machine_id, name, created_by, created_at, running, packs_snapshot_json)
             VALUES ($1, 'clean', 'alice@example.com', $2, TRUE, '[]'::jsonb)",
        )
        .bind(machine_id.to_string())
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO machine_archives (machine_id, path, size_bytes, archived_at, snapshots_json)
             VALUES ($1, '/archive/win-lab.tar.zst', 1048576, $2, '[\"clean\",\"before-agent\"]')",
        )
        .bind(machine_id.to_string())
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO console_recordings (id, machine_id, machine_name, started_by, started_at, ended_at, duration_secs, size_bytes, protocol, file_path, capped)
             VALUES ($1, $2, 'win-lab', 'alice@example.com', $3, $4, 3600, 4096, 'rdp', '/rec/1.guac', FALSE)",
        )
        .bind(recording_id.to_string())
        .bind(machine_id.to_string())
        .bind(&t0_s)
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO jobs (id, kind, state, machine_id, user_id, message, error_json, created_at, updated_at, steps_json, step_index)
             VALUES ($1, 'create_machine', 'failed', $2, $3, 'boom',
                     '{\"code\":\"backend\",\"message\":\"boom\",\"hint\":null,\"field\":null}',
                     $4, $5, '[\"Clone\",\"Boot\"]', 1)",
        )
        .bind(job_id.to_string())
        .bind(machine_id.to_string())
        .bind(user_id.to_string())
        .bind(&t0_s)
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("INSERT INTO job_log (job_id, at, message) VALUES ($1, $2, 'started')")
            .bind(job_id.to_string())
            .bind(&t0_s)
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO job_timings (kind, key, seconds, finished_at) VALUES ('create', 'win11-24h2', 120, $1)",
        )
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO audit_log (at, user_id, user_login, action, target_kind, target_id, detail_json)
             VALUES ($1, $2, 'alice@example.com', 'machine.create', 'machine', $3, '{\"name\":\"win-lab\"}'),
                    ($4, NULL, 'system', 'machine.stop', 'machine', $3, '{}')",
        )
        .bind(&t0_s)
        .bind(user_id.to_string())
        .bind(machine_id.to_string())
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO settings (key, value_json, updated_at, updated_by)
             VALUES ('migration_test_flag', '{\"enabled\":true}', $1, 'alice@example.com')",
        )
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("INSERT INTO labd_instance (id, instance_id, created_at) VALUES (1, $1, $2)")
            .bind(instance_uuid.to_string())
            .bind(&t0_s)
            .execute(&pool)
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO active_build_vms (node_id, vm_name, job_id, created_at) VALUES ('kvm-1', 'tl-build-1', $1, $2)",
        )
        .bind(job_id.to_string())
        .bind(&t0_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO upload_sessions (id, node_id, user_id, job_id, purpose, target_kind, storage_backend,
                                          object_key, part_size_bytes, max_bytes, written_bytes, expires_at, created_at)
             VALUES ($1, 'kvm-1', $2, $3, 'golden', 'data', 'local_fs', 'golden/win11.qcow2', 67108864, 1073741824, 1024, $4, $5)",
        )
        .bind(upload_id.to_string())
        .bind(user_id.to_string())
        .bind(job_id.to_string())
        .bind(&t2_s)
        .bind(&t0_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO software_packs (id, slug, name, description, version, category, source, manifest_json, created_at, updated_at)
             VALUES ($1, 'endpoint-agent', 'Acme Endpoint Agent', 'Agent', '1.0.0', 'endpoint-agent', 'ui', $2::jsonb, $3, $4)",
        )
        .bind(pack_id.to_string())
        .bind(&pack_manifest_json)
        .bind(&t0_s)
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO pack_profiles (id, pack_id, name, params_json, help_overrides_json, os_overrides_json, created_at, updated_at)
             VALUES ($1, $2, 'Prod', '{\"tenant\":\"acme\"}'::jsonb, '{}'::jsonb, '{}'::jsonb, $3, $4)",
        )
        .bind(profile_id.to_string())
        .bind(pack_id.to_string())
        .bind(&t0_s)
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO pack_artifacts (id, pack_id, profile_id, os, source, file_name, sha256, size_bytes, fetched_at, created_at)
             VALUES ($1, $2, $3, 'windows', 'upload', 'agent.msi', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 2048, $4, $5)",
        )
        .bind(artifact_id.to_string())
        .bind(pack_id.to_string())
        .bind(profile_id.to_string())
        .bind(&t1_s)
        .bind(&t0_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO pack_profile_secrets (profile_id, param_key, ciphertext, updated_at)
             VALUES ($1, 'reg_code', 'v1:placeholder', $2)",
        )
        .bind(profile_id.to_string())
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO machine_packs (machine_id, pack_id, profile_id, state, healthy, installed_at, checked_at, logs_job_id, logs_collected_at, logs_size_bytes, updated_at)
             VALUES ($1, $2, $3, 'installed', TRUE, $4, $5, $6, $5, 512, $5)",
        )
        .bind(machine_id.to_string())
        .bind(pack_id.to_string())
        .bind(profile_id.to_string())
        .bind(&t0_s)
        .bind(&t1_s)
        .bind(job_id.to_string())
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO machine_pack_steps (machine_id, pack_id, step_index, done_by, done_at)
             VALUES ($1, $2, 0, $3, $4)",
        )
        .bind(machine_id.to_string())
        .bind(pack_id.to_string())
        .bind(user_id.to_string())
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO runbook_scripts (id, slug, name, description, category, source, manifest_json, created_at, updated_at)
             VALUES ($1, 'diag-check', 'Diagnostics', '', 'general', 'ui', $2::jsonb, $3, $4)",
        )
        .bind(runbook_id.to_string())
        .bind(&runbook_manifest_json)
        .bind(&t0_s)
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO runbook_secrets (script_id, param_key, ciphertext, updated_at)
             VALUES ($1, 'api_key', 'v1:placeholder', $2)",
        )
        .bind(runbook_id.to_string())
        .bind(&t1_s)
        .execute(&pool)
        .await
        .unwrap();

        // 3. Run full MIGRATOR (validates 0001+0002 checksums and applies 0003).
        MIGRATOR.run(&pool).await.unwrap();

        // 4. Verify native PostgreSQL column types in information_schema.
        let expected_types: &[(&str, &str, &str)] = &[
            ("users", "id", "uuid"),
            ("users", "created_at", "timestamp with time zone"),
            ("users", "disabled_at", "timestamp with time zone"),
            ("api_tokens", "id", "uuid"),
            ("api_tokens", "scopes", "jsonb"),
            ("nodes", "labels_json", "jsonb"),
            ("nodes", "capabilities_json", "jsonb"),
            ("nodes", "created_at", "timestamp with time zone"),
            ("machines", "id", "uuid"),
            ("machines", "network_condition", "jsonb"),
            ("machines", "forked_from_machine_id", "uuid"),
            ("machine_guest", "machine_id", "uuid"),
            ("machine_guest", "seed_path", "text"),
            ("machine_archives", "snapshots_json", "jsonb"),
            ("jobs", "error_json", "jsonb"),
            ("jobs", "steps_json", "jsonb"),
            ("audit_log", "at", "timestamp with time zone"),
            ("audit_log", "user_id", "uuid"),
            ("audit_log", "detail_json", "jsonb"),
            ("settings", "value_json", "jsonb"),
            ("labd_instance", "instance_id", "uuid"),
            ("images", "id", "uuid"),
            ("image_build_inputs", "image_id", "uuid"),
            ("image_build_inputs", "source_image_id", "uuid"),
            ("upload_sessions", "id", "uuid"),
            ("software_packs", "id", "uuid"),
            ("machine_packs", "logs_job_id", "uuid"),
            ("runbook_scripts", "id", "uuid"),
        ];
        for (table, col, want) in expected_types {
            let got: String = sqlx::query_scalar(
                "SELECT data_type FROM information_schema.columns
                 WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2",
            )
            .bind(table)
            .bind(col)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(got, *want, "{table}.{col} data_type");
        }

        // 5. Verify all pre-0003 rows read back losslessly via Rust DB accessors.
        let u_auth = get_user_auth_record(&pool, user_id).await.unwrap().unwrap();
        assert_eq!(u_auth.user.id, user_id);
        assert_eq!(u_auth.user.created_at, t0);
        assert_eq!(u_auth.disabled_at, None, "empty string becomes NULL");

        let sess = get_session(&pool, session_id).await.unwrap().unwrap();
        assert_eq!(sess.user_id, user_id);
        assert_eq!(sess.expires_at, t2);

        let invites = list_invites(&pool).await.unwrap();
        assert_eq!(invites.len(), 1);
        assert_eq!(invites[0].id, invite_id);
        assert_eq!(invites[0].purpose, InvitePurpose::Invite);

        assert_eq!(
            count_remaining_recovery_codes(&pool, user_id)
                .await
                .unwrap(),
            1
        );

        let tok = get_token(&pool, token_id).await.unwrap().unwrap();
        assert_eq!(tok.scopes, vec![TokenScope::Read, TokenScope::Vm]);
        assert_eq!(tok.last_used_at, Some(t1));

        let tour = crate::api::tour::load(&pool, user_id).await.unwrap();
        assert!(tour.seen);
        assert_eq!(tour.seen_at.as_deref(), Some(t1_s.as_str()));

        let node = get_node(&pool, "kvm-1").await.unwrap().unwrap();
        assert_eq!(node.labels, vec!["gpu", "nvme"]);
        assert!(node.capabilities.live_snapshots);
        assert_eq!(node.last_seen_at, Some(t1));

        let jtokens = list_join_tokens(&pool).await.unwrap();
        assert_eq!(jtokens[0].id, join_token_id);
        assert_eq!(jtokens[0].used_at, Some(t1));

        let m = get_machine(&pool, machine_id).await.unwrap().unwrap();
        assert_eq!(m.owner_id, user_id);
        assert_eq!(m.network_condition.mode, NetworkMode::Offline);
        assert_eq!(m.forked_from_machine_id, Some(parent_machine_id));
        let arch = m.archive.as_ref().unwrap();
        assert_eq!(arch.archived_at, t1);
        assert_eq!(arch.snapshots, vec!["clean", "before-agent"]);

        let guest = crate::images::store::get_guest(&pool, &sb, machine_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(guest.image_id, Some(golden_image_id));
        assert_eq!(guest.password, "s3cr3t-guest-pw");
        assert_eq!(
            guest.seed_path.as_deref(),
            Some("/var/lib/labd/seeds/tl-win-lab.iso")
        );

        assert_eq!(
            snapshot_packs(&pool, machine_id, "clean").await.unwrap(),
            Some(Vec::new())
        );

        let (rec, rec_path) = get_recording(&pool, recording_id).await.unwrap().unwrap();
        assert_eq!(rec.protocol, ConsoleProtocol::Rdp);
        assert_eq!(rec.ended_at, Some(t1));
        assert_eq!(rec_path, "/rec/1.guac");

        let job = get_job(&pool, job_id).await.unwrap().unwrap();
        assert_eq!(job.steps, vec!["Clone", "Boot"]);
        assert_eq!(job.error.as_ref().unwrap().code, "backend");
        let logs = job_log(&pool, job_id, 10).await.unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].at, t0);

        let audits = list_audit(&pool, None, 10).await.unwrap();
        assert_eq!(audits.len(), 2);
        assert_eq!(audits[0].user_id, None);
        assert_eq!(audits[1].user_id, Some(user_id));
        assert_eq!(audits[1].detail, serde_json::json!({"name": "win-lab"}));

        let flag: serde_json::Value = get_setting(&pool, "migration_test_flag")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(flag, serde_json::json!({"enabled": true}));
        assert_eq!(default_quota(&pool).await.unwrap().max_vcpus, 16);

        assert_eq!(instance_id(&pool).await.unwrap(), instance_uuid.to_string());

        let img = crate::images::store::get_image(&pool, golden_image_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(img.image.kind, ImageKind::Golden);
        assert_eq!(img.image.state, ImageState::Ready);
        assert_eq!(img.built_from, Some(iso_image_id));
        assert_eq!(
            crate::images::store::list_image_build_inputs(&pool, golden_image_id)
                .await
                .unwrap(),
            vec![iso_image_id]
        );

        assert_eq!(
            list_active_build_vms(&pool, "kvm-1").await.unwrap(),
            vec![("tl-build-1".to_owned(), Some(job_id))]
        );

        let up = get_upload_session(&pool, upload_id).await.unwrap().unwrap();
        assert_eq!(up.purpose, UploadPurpose::Golden);
        assert_eq!(up.user_id, Some(user_id));
        assert_eq!(up.job_id, Some(job_id));

        let pack = crate::packs::store::get_pack(&pool, pack_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pack.slug, "endpoint-agent");
        let prof = crate::packs::store::get_profile(&pool, profile_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prof.secret_keys_set, vec!["reg_code"]);
        let art = crate::packs::store::get_artifact_by_id(&pool, artifact_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(art.profile_id, Some(profile_id));
        let mp = crate::packs::store::get_machine_pack(&pool, machine_id, pack_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mp.state, HealthState::Installed);
        assert_eq!(mp.logs.as_ref().unwrap().job_id, job_id);
        assert_eq!(
            crate::packs::store::count_guided_steps_done(&pool, machine_id, pack_id)
                .await
                .unwrap(),
            1
        );
        let rb = crate::packs::store::get_runbook(&pool, runbook_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rb.slug, "diag-check");
        assert_eq!(rb.secret_keys_set, vec!["api_key"]);

        // 6. Verify recreated FK constraints are actively enforced on native UUID columns.
        let fk_err = sqlx::query(
            "INSERT INTO user_sessions (id, user_id, token_hash, created_at, expires_at, last_seen_at)
             VALUES ($1, $2, 'orphan_hash', $3, $4, $3)",
        )
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .bind(t0)
        .bind(t2)
        .execute(&pool)
        .await
        .unwrap_err();
        assert!(
            is_foreign_key_violation(&fk_err),
            "expected FK violation after 0003 migration, got {fk_err:?}"
        );

        pool.close().await;
    }

    #[tokio::test]
    async fn open_pool_configures_pg_statement_and_lock_timeouts() {
        let tdb = TestDb::create().await.unwrap();
        let pool = open_with_max_connections(&tdb.url, 2).await.unwrap();
        let stmt_timeout: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        let lock_timeout: String = sqlx::query_scalar("SHOW lock_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        let idle_timeout: String = sqlx::query_scalar("SHOW idle_in_transaction_session_timeout")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stmt_timeout, "30s");
        assert_eq!(lock_timeout, "10s");
        assert_eq!(idle_timeout, "1min");
        pool.close().await;
    }

    #[tokio::test]
    async fn leader_keepalive_self_fences_promptly_on_blackholed_connection() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let tdb = TestDb::create().await.unwrap();
        let upstream_opts = connect_options(&tdb.url).unwrap();
        let upstream_socket = upstream_opts.get_socket().cloned();
        let upstream_host = upstream_opts.get_host().to_owned();
        let upstream_port = upstream_opts.get_port();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let blackhole = Arc::new(AtomicBool::new(false));
        let blackhole_notify = Arc::new(Notify::new());
        let bh_flag = blackhole.clone();
        let bh_notify = blackhole_notify.clone();

        let proxy = tokio::spawn(async move {
            let Ok((mut client, _)) = listener.accept().await else {
                return;
            };
            #[cfg(unix)]
            if let Some(sock_dir) = upstream_socket.or_else(|| {
                upstream_host
                    .starts_with('/')
                    .then(|| std::path::PathBuf::from(&upstream_host))
            }) {
                let sock = sock_dir.join(format!(".s.PGSQL.{upstream_port}"));
                let Ok(mut upstream) = tokio::net::UnixStream::connect(&sock).await else {
                    return;
                };
                let (mut cr, mut cw) = client.split();
                let (mut ur, mut uw) = upstream.split();
                let mut cbuf = [0u8; 4096];
                let mut ubuf = [0u8; 4096];
                loop {
                    if bh_flag.load(Ordering::SeqCst) {
                        // Simulate a blackholed TCP partition: keep sockets open without sending FIN/RST.
                        std::future::pending::<()>().await;
                    }
                    tokio::select! {
                        () = bh_notify.notified() => {
                            std::future::pending::<()>().await;
                        }
                        n = cr.read(&mut cbuf) => match n {
                            Ok(0) | Err(_) => break,
                            Ok(n) => if uw.write_all(&cbuf[..n]).await.is_err() { break; },
                        },
                        n = ur.read(&mut ubuf) => match n {
                            Ok(0) | Err(_) => break,
                            Ok(n) => if cw.write_all(&ubuf[..n]).await.is_err() { break; },
                        },
                    }
                }
                return;
            }
            let Ok(mut upstream) =
                tokio::net::TcpStream::connect((upstream_host.as_str(), upstream_port)).await
            else {
                return;
            };
            let (mut cr, mut cw) = client.split();
            let (mut ur, mut uw) = upstream.split();
            let mut cbuf = [0u8; 4096];
            let mut ubuf = [0u8; 4096];
            loop {
                if bh_flag.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                tokio::select! {
                    () = bh_notify.notified() => {
                        std::future::pending::<()>().await;
                    }
                    n = cr.read(&mut cbuf) => match n {
                        Ok(0) | Err(_) => break,
                        Ok(n) => if uw.write_all(&cbuf[..n]).await.is_err() { break; },
                    },
                    n = ur.read(&mut ubuf) => match n {
                        Ok(0) | Err(_) => break,
                        Ok(n) => if cw.write_all(&ubuf[..n]).await.is_err() { break; },
                    },
                }
            }
        });

        let user = upstream_opts.get_username();
        let db_name = tdb.name();
        let proxy_url = format!("postgres://{user}:testlab@{proxy_addr}/{db_name}");
        let mut lock = LeaderLock::acquire(&proxy_url).await.unwrap();
        assert!(lock.verify_held().await.unwrap());

        let shutdown = CancellationToken::new();
        let tracker = TaskTracker::new();
        let fenced = lock.spawn_keepalive(shutdown.clone(), &tracker, Duration::from_millis(150));

        // Blackhole the TCP proxy so `verify_held` hangs without RST/FIN.
        blackhole.store(true, Ordering::SeqCst);
        blackhole_notify.notify_waiters();

        tokio::time::timeout(Duration::from_secs(3), shutdown.cancelled())
            .await
            .expect("blackholed Postgres connection must trigger leader self-fencing promptly");
        assert!(fenced.load(Ordering::SeqCst));

        tracker.close();
        tokio::time::timeout(Duration::from_secs(2), tracker.wait())
            .await
            .expect("keepalive task must exit promptly after self-fencing");
        proxy.abort();
    }

    #[tokio::test]
    async fn fail_orphaned_job_is_noop_for_terminal_jobs() {
        use lab_core::{Job, JobKind, JobState};

        let tdb = TestDb::create().await.unwrap();
        let (user, _) = upsert_user(&tdb, "ops@example.com", "Ops").await.unwrap();
        let ts = now();

        let succeeded_id = Uuid::new_v4();
        insert_job(
            &tdb,
            &Job {
                id: succeeded_id,
                kind: JobKind::CreateMachine,
                state: JobState::Succeeded,
                machine_id: None,
                machine_name: None,
                machine_imported: None,
                user_id: Some(user.id),
                message: "Done".into(),
                progress: Some(1.0),
                eta_seconds: None,
                step_index: None,
                step_count: None,
                step_label: None,
                steps: vec![],
                error: None,
                created_at: ts,
                updated_at: ts,
            },
        )
        .await
        .unwrap();

        assert!(
            fail_orphaned_job(&tdb, succeeded_id)
                .await
                .unwrap()
                .is_none(),
            "fail_orphaned_job must return None for already-succeeded jobs"
        );
        let unchanged = get_job(&tdb, succeeded_id).await.unwrap().unwrap();
        assert_eq!(unchanged.state, JobState::Succeeded);

        let running_id = Uuid::new_v4();
        insert_job(
            &tdb,
            &Job {
                id: running_id,
                kind: JobKind::CreateMachine,
                state: JobState::Running,
                machine_id: None,
                machine_name: None,
                machine_imported: None,
                user_id: Some(user.id),
                message: "Working".into(),
                progress: Some(0.5),
                eta_seconds: None,
                step_index: None,
                step_count: None,
                step_label: None,
                steps: vec![],
                error: None,
                created_at: ts,
                updated_at: ts,
            },
        )
        .await
        .unwrap();

        let failed = fail_orphaned_job(&tdb, running_id)
            .await
            .unwrap()
            .expect("running orphaned job must be transitioned to failed");
        assert_eq!(failed.state, JobState::Failed);
    }

    #[tokio::test]
    async fn is_user_disabled_fails_closed_and_first_admin_skips_disabled_admins() {
        use lab_core::Role;

        let tdb = TestDb::create().await.unwrap();
        // Missing UUID must fail closed (`true`).
        assert!(is_user_disabled(&tdb, Uuid::new_v4()).await.unwrap());

        let (admin1, _) = upsert_user(&tdb, "a1@example.com", "Admin 1")
            .await
            .unwrap();
        let (admin2, _) = upsert_user(&tdb, "a2@example.com", "Admin 2")
            .await
            .unwrap();
        update_user(&tdb, admin2.id, &Role::Admin, &admin2.quota)
            .await
            .unwrap();

        assert_eq!(first_admin(&tdb).await.unwrap().unwrap().id, admin1.id);
        assert!(!is_user_disabled(&tdb, admin1.id).await.unwrap());

        // Case-insensitive lookup in `get_user_by_login`.
        assert_eq!(
            get_user_by_login(&tdb, "A1@Example.COM")
                .await
                .unwrap()
                .unwrap()
                .id,
            admin1.id
        );

        // Disabling earliest admin causes `first_admin` to return the next active admin.
        set_user_disabled_checked(&tdb, admin1.id, true)
            .await
            .unwrap();
        assert!(is_user_disabled(&tdb, admin1.id).await.unwrap());
        assert_eq!(first_admin(&tdb).await.unwrap().unwrap().id, admin2.id);
    }

    #[tokio::test]
    async fn migration_0007_enforces_uniqueness_snapshot_fk_and_token_check() {
        use lab_core::{Image, ImageKind, ImageState, ProviderKind};

        let tdb = TestDb::create().await.unwrap();
        let (user, _) = upsert_user(&tdb, "owner@example.com", "Owner")
            .await
            .unwrap();
        ensure_local_node(&tdb, ProviderKind::Libvirt, 4096)
            .await
            .unwrap();
        let ts = now();

        // 1. Case-insensitive machine uniqueness per owner.
        let m1_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO machines (id, name, os, os_variant, owner_id, provider, backend_ref, state, vcpus, memory_mib, disk_gib, created_at, state_changed_at, node_id)
             VALUES ($1, 'DevBox', 'linux', 'ubuntu-24.04', $2, 'libvirt', 'tl-devbox-1', 'stopped', 2, 2048, 20, $3, $3, 'local')",
        )
        .bind(m1_id)
        .bind(user.id)
        .bind(ts)
        .execute(&*tdb)
        .await
        .unwrap();

        let dup_machine = sqlx::query(
            "INSERT INTO machines (id, name, os, os_variant, owner_id, provider, backend_ref, state, vcpus, memory_mib, disk_gib, created_at, state_changed_at, node_id)
             VALUES ($1, 'devbox', 'linux', 'ubuntu-24.04', $2, 'libvirt', 'tl-devbox-2', 'stopped', 2, 2048, 20, $3, $3, 'local')",
        )
        .bind(Uuid::new_v4())
        .bind(user.id)
        .bind(ts)
        .execute(&*tdb)
        .await
        .unwrap_err();
        assert!(
            is_unique_violation(&dup_machine),
            "expected unique violation on case-variant machine name, got {dup_machine:?}"
        );

        // 2. Case-insensitive custom image name uniqueness.
        let img1 = crate::images::store::ImageRecord {
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: "ubuntu-24.04".into(),
                kind: ImageKind::Golden,
                name: "GoldBase".into(),
                path: "/tmp/gold1.qcow2".into(),
                state: ImageState::Ready,
                size_bytes: Some(1024),
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: ts,
                custom: Some(lab_core::CustomImageInfo {
                    os: lab_core::OsFamily::Linux,
                    description: String::new(),
                    created_by: user.id,
                    created_by_login: user.login.clone(),
                    source_machine_id: m1_id,
                    source_machine_name: "DevBox".into(),
                    disk_gib: 20,
                    boot_mode: lab_core::BaseImageBootMode::Generalized,
                    hardware: None,
                }),
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec![],
            },
            source_url: None,
            built_from: None,
        };
        crate::images::store::insert_image(&tdb, &img1)
            .await
            .unwrap();
        let mut img2 = img1.clone();
        img2.image.id = Uuid::new_v4();
        img2.image.name = "goldbase".into();
        img2.image.path = "/tmp/gold2.qcow2".into();
        assert!(
            crate::images::store::insert_image(&tdb, &img2)
                .await
                .is_err(),
            "duplicate case-variant custom image name must be rejected by DB unique index"
        );

        // 3. `snapshot_meta` FK rejects orphan rows and cascades on machine delete.
        let orphan_snap = sqlx::query(
            "INSERT INTO snapshot_meta (machine_id, name, created_by, created_at)
             VALUES ($1, 'clean', 'owner@example.com', $2)",
        )
        .bind(Uuid::new_v4())
        .bind(ts)
        .execute(&*tdb)
        .await
        .unwrap_err();
        assert!(
            is_foreign_key_violation(&orphan_snap),
            "expected FK violation for orphan snapshot_meta, got {orphan_snap:?}"
        );

        sqlx::query(
            "INSERT INTO snapshot_meta (machine_id, name, created_by, created_at)
             VALUES ($1, 'clean', 'owner@example.com', $2)",
        )
        .bind(m1_id)
        .bind(ts)
        .execute(&*tdb)
        .await
        .unwrap();
        sqlx::query("DELETE FROM machines WHERE id = $1")
            .bind(m1_id)
            .execute(&*tdb)
            .await
            .unwrap();
        let remaining_snaps: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM snapshot_meta WHERE machine_id = $1")
                .bind(m1_id)
                .fetch_one(&*tdb)
                .await
                .unwrap();
        assert_eq!(
            remaining_snaps, 0,
            "snapshot_meta must cascade on machine delete"
        );

        // 4. `api_tokens.allowed_secret_refs` rejects NULL elements.
        let (tok, _) = create_token(
            &tdb,
            user.id,
            "t1",
            &[lab_core::TokenScope::Read],
            None,
            None,
        )
        .await
        .unwrap();
        let null_elem = sqlx::query(
            "UPDATE api_tokens SET allowed_secret_refs = ARRAY[NULL]::text[] WHERE id = $1",
        )
        .bind(tok.id)
        .execute(&*tdb)
        .await;
        assert!(
            null_elem.is_err(),
            "api_tokens.allowed_secret_refs must reject NULL array elements"
        );
    }
}
