//! PostgreSQL 17 persistence layer.
//!
//! Runtime-checked queries only (no compile-time `query!` macros), so builds do not require
//! `DATABASE_URL`. Domain queries are split by table group and re-exported at `crate::db`
//! for ergonomic call sites.

pub mod archives;
pub mod audit;
pub mod instance;
pub mod jobs;
pub mod machines;
pub mod nodes;
pub mod recordings;
pub mod sessions;
pub mod settings;
pub mod snapshots;
pub mod tokens;
pub mod uploads;
pub mod users;

pub use archives::*;
pub use audit::*;
pub use instance::*;
pub use jobs::*;
pub use machines::*;
pub use nodes::*;
pub use recordings::*;
pub use sessions::*;
pub use settings::*;
pub use snapshots::*;
pub use tokens::*;
pub use uploads::*;
pub use users::*;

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

/// Statement / lock wait timeout applied to pool connections.
pub const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

/// Parse PostgreSQL connection options from a `postgres://` URL.
pub fn connect_options(database_url: &str) -> anyhow::Result<PgConnectOptions> {
    PgConnectOptions::from_str(database_url)
        .with_context(|| "invalid PostgreSQL database_url (expected postgres://...)")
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
    let opts = connect_options(database_url)?;
    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(ACQUIRE_TIMEOUT)
        .connect_with(opts)
        .await
        .context("failed to connect to PostgreSQL")?;
    MIGRATOR
        .run(&pool)
        .await
        .context("failed to run PostgreSQL migrations")?;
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
        let opts = connect_options(database_url)?;
        let conn = PgConnection::connect_with(&opts)
            .await
            .context("failed to open dedicated leader-lock PostgreSQL connection")?;
        let lock = PgAdvisoryLock::with_key(PgAdvisoryLockKey::BigInt(LEADER_LOCK_KEY));
        match lock
            .try_acquire(conn)
            .await
            .context("failed to execute pg_try_advisory_lock for labd leader guard")?
        {
            Either::Left(guard) => Ok(Self { guard }),
            Either::Right(conn) => {
                let _ = conn.close().await;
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
        tracker.spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await; // consume immediate initial tick
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => {
                        if let Err(e) = self.release().await {
                            tracing::debug!(error = %e, "leader lock release on shutdown returned error");
                        }
                        break;
                    }
                    _ = tick.tick() => {
                        match self.verify_held().await {
                            Ok(true) => {}
                            Ok(false) => {
                                tracing::error!(
                                    lock_key = format_args!("0x{LEADER_LOCK_KEY:016X}"),
                                    "PostgreSQL leader advisory lock was lost; self-fencing and shutting down immediately"
                                );
                                fenced.store(true, Ordering::SeqCst);
                                shutdown.cancel();
                                break;
                            }
                            Err(e) => {
                                tracing::error!(
                                    error = %e,
                                    "PostgreSQL leader-lock keepalive failed; self-fencing and shutting down immediately"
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
        let opts = connect_options(&url)?;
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

pub(crate) fn uuid(s: &str) -> LabResult<Uuid> {
    Uuid::from_str(s).map_err(internal)
}

/// Fixed-width UTC timestamp (microseconds) that sorts lexicographically.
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

/// Parse an RFC 3339 timestamp stored by [`fmt_ts`].
pub fn parse_ts(s: &str) -> LabResult<OffsetDateTime> {
    OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).map_err(internal)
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
        assert_eq!(parse_ts(&fmt_ts(t)).unwrap(), t);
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
}
