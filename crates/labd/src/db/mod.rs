//! SQLite persistence layer.
//!
//! Runtime-checked queries only (no compile-time `query!` macros), so builds do not require
//! `DATABASE_URL`. Domain queries are split by table group and re-exported at `crate::db`
//! for ergonomic call sites.

pub mod archives;
pub mod audit;
pub mod instance;
pub mod jobs;
pub mod machines;
pub mod recordings;
pub mod settings;
pub mod snapshots;
pub mod tokens;
pub mod users;

pub use archives::*;
pub use audit::*;
pub use instance::*;
pub use jobs::*;
pub use machines::*;
pub use recordings::*;
pub use settings::*;
pub use snapshots::*;
pub use tokens::*;
pub use users::*;

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use lab_core::{LabError, LabResult};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error::internal;

/// Shared SQLite connection pool.
pub type Db = SqlitePool;

/// Embedded SQLite schema migrations from `crates/labd/migrations`.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Open (creating if needed) the database at `path` and run migrations.
pub async fn open(path: &Path) -> anyhow::Result<Db> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)?;
    }
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(connect_options(path))
        .await?;
    MIGRATOR.run(&pool).await?;
    tighten_sqlite_permissions(path)?;
    Ok(pool)
}

/// Enforce `0600` permissions on the SQLite database file and its `-wal`/`-shm` sidecars so
/// non-service local users (including QEMU) cannot read database contents.
#[cfg(unix)]
fn tighten_sqlite_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let raw = path.to_string_lossy();
    if raw == ":memory:" || raw.starts_with("file::memory:") {
        return Ok(());
    }
    let perms = std::fs::Permissions::from_mode(0o600);
    for suffix in ["", "-wal", "-shm"] {
        let mut os = path.as_os_str().to_owned();
        os.push(suffix);
        let p = std::path::PathBuf::from(os);
        match std::fs::set_permissions(&p, perms.clone()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten_sqlite_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// How long a statement waits for another connection's write lock before failing with
/// `SQLITE_BUSY` ("database is locked").
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// SQLite connection settings tuned for concurrent reads and heavy VM disk I/O.
///
/// * WAL mode: readers never block on a writer.
/// * `synchronous = NORMAL`: commits append to the WAL without an fsync per write; only
///   checkpoints fsync. Because `labd` shares its disk with VM disks and image builds,
///   per-commit fsyncs stall the single writer lock and trigger `SQLITE_BUSY`. `NORMAL` in
///   WAL mode preserves database integrity (a power loss can only drop the last few commits).
/// * [`BUSY_TIMEOUT`]: writers wait out transient lock contention rather than failing fast.
pub fn connect_options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT)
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

pub(super) fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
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

pub(super) fn dec<T: DeserializeOwned>(s: &str) -> LabResult<T> {
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .map_err(|e| LabError::Other(format!("bad enum value {s:?} in database: {e}").into()))
}

pub(super) fn uuid(s: &str) -> LabResult<Uuid> {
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

    #[cfg(unix)]
    #[tokio::test]
    async fn open_sets_sqlite_permissions_to_0600() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("labd.sqlite");
        let _pool = open(&db_path).await.unwrap();
        let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected 0600 on labd.sqlite, got {mode:o}");
        for suffix in ["-wal", "-shm"] {
            let p = dir.path().join(format!("labd.sqlite{suffix}"));
            if p.exists() {
                let m = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(m, 0o600, "expected 0600 on {p:?}, got {m:o}");
            }
        }
    }

    #[tokio::test]
    async fn touch_token_last_used_debounces_within_60_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open(&dir.path().join("labd.sqlite")).await.unwrap();
        let (u, _) = upsert_user(&pool, "alice@example.com", "alice")
            .await
            .unwrap();
        let (tok, _) = create_token(
            &pool,
            u.id,
            "debounce-test",
            &[lab_core::TokenScope::Read],
            None,
            None,
        )
        .await
        .unwrap();

        assert!(
            touch_token_last_used(&pool, tok.id).await.unwrap(),
            "first touch should update last_used_at"
        );
        assert!(
            !touch_token_last_used(&pool, tok.id).await.unwrap(),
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
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("labd.sqlite");
        let db = open(&path).await.unwrap();
        let first = instance_id(&db).await.unwrap();
        assert!(Uuid::parse_str(&first).is_ok(), "{first}");
        assert_eq!(instance_id(&db).await.unwrap(), first);
        db.close().await;
        // Survives a restart; another database gets another id.
        let db = open(&path).await.unwrap();
        assert_eq!(instance_id(&db).await.unwrap(), first);
        let other = open(&dir.path().join("other.sqlite")).await.unwrap();
        assert_ne!(instance_id(&other).await.unwrap(), first);
    }
}
