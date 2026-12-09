//! SQLite persistence. Runtime-checked queries only (no `query!` macros), so building
//! doesn't need a DATABASE_URL. Rows are mapped to lab-core types here.

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use std::collections::HashMap;

use lab_core::{
    ApiError, AuditEntry, Job, JobLogLine, LabError, LabResult, Machine, MachineState, Quota,
    Resources, Role, User,
};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{FromRow, SqlitePool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error::internal;

pub type Db = SqlitePool;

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
    Ok(pool)
}

/// How long a statement waits for another connection's write lock before failing with
/// "database is locked" (SQLITE_BUSY).
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// Connection settings (WP-25).
///
/// * WAL: readers never wait for the writer.
/// * `synchronous = NORMAL`: a commit appends to the WAL without an fsync; only
///   checkpoints fsync. With the default (FULL) every commit fsyncs while it holds the
///   write lock, and labd shares its disk with VM disks and image builds: under that I/O
///   an fsync took seconds, every other write queued behind it, and writes that waited
///   longer than the busy timeout failed with "database is locked" (seen in production
///   while two Windows image builds ran). NORMAL in WAL mode can't corrupt the database;
///   a power cut can lose the last commits.
/// * [`BUSY_TIMEOUT`]: a write that has to wait for a slow one waits rather than fails.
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

trait DbExt<T> {
    fn db(self) -> LabResult<T>;
}
impl<T> DbExt<T> for Result<T, sqlx::Error> {
    fn db(self) -> LabResult<T> {
        self.map_err(internal)
    }
}

fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
}

/// Enum → its serde (snake_case) name.
pub fn enc<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        other => panic!("enc() is for unit enums, got {other:?}"),
    }
}

fn dec<T: DeserializeOwned>(s: &str) -> LabResult<T> {
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .map_err(|e| LabError::Other(format!("bad enum value {s:?} in database: {e}").into()))
}

fn uuid(s: &str) -> LabResult<Uuid> {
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

pub fn parse_ts(s: &str) -> LabResult<OffsetDateTime> {
    OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).map_err(internal)
}

pub fn now() -> OffsetDateTime {
    // Truncate to what we store, so values round-trip exactly.
    let t = OffsetDateTime::now_utc();
    t.replace_nanosecond(t.microsecond() * 1000).unwrap_or(t)
}

// ---------- instance id (WP-17) ----------

/// This labd's stable instance id: a random UUID created on first start, then always the
/// same (it is stamped into every VM this labd defines).
pub async fn instance_id(db: &Db) -> LabResult<String> {
    sqlx::query(
        "INSERT INTO labd_instance (id, instance_id, created_at) VALUES (1, ?1, ?2)
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .db()?;
    sqlx::query_scalar("SELECT instance_id FROM labd_instance WHERE id = 1")
        .fetch_one(db)
        .await
        .db()
}

// ---------- settings ----------

pub async fn get_setting<T: DeserializeOwned>(db: &Db, key: &str) -> LabResult<Option<T>> {
    let v: Option<String> = sqlx::query_scalar("SELECT value_json FROM settings WHERE key = ?1")
        .bind(key)
        .fetch_optional(db)
        .await
        .db()?;
    v.map(|s| serde_json::from_str(&s).map_err(internal))
        .transpose()
}

pub async fn set_setting<T: Serialize>(db: &Db, key: &str, value: &T) -> LabResult<()> {
    let json = serde_json::to_string(value).map_err(internal)?;
    sqlx::query(
        "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
    )
    .bind(key)
    .bind(json)
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// A setting with who/when: `(value, updated_at, updated_by)`.
pub async fn get_setting_meta<T: DeserializeOwned>(
    db: &Db,
    key: &str,
) -> LabResult<Option<(T, OffsetDateTime, Option<String>)>> {
    let row: Option<(String, String, Option<String>)> =
        sqlx::query_as("SELECT value_json, updated_at, updated_by FROM settings WHERE key = ?1")
            .bind(key)
            .fetch_optional(db)
            .await
            .db()?;
    row.map(|(v, at, by)| {
        Ok((
            serde_json::from_str(&v).map_err(internal)?,
            parse_ts(&at)?,
            by,
        ))
    })
    .transpose()
}

/// Save a setting and record who changed it.
pub async fn set_setting_by<T: Serialize>(
    db: &Db,
    key: &str,
    value: &T,
    by: &str,
) -> LabResult<()> {
    let json = serde_json::to_string(value).map_err(internal)?;
    sqlx::query(
        "INSERT INTO settings (key, value_json, updated_at, updated_by) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json,
             updated_at = excluded.updated_at, updated_by = excluded.updated_by",
    )
    .bind(key)
    .bind(json)
    .bind(fmt_ts(now()))
    .bind(by)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

pub async fn default_quota(db: &Db) -> LabResult<Quota> {
    Ok(get_setting(db, "default_quota").await?.unwrap_or(Quota {
        max_vcpus: 16,
        max_memory_mib: 32768,
        max_disk_gib: 400,
        max_running: 3,
    }))
}

// ---------- users ----------

#[derive(FromRow)]
struct UserRow {
    id: String,
    login: String,
    display_name: String,
    role: String,
    quota_max_vcpus: i64,
    quota_max_memory_mib: i64,
    quota_max_disk_gib: i64,
    quota_max_running: i64,
    created_at: String,
}

impl TryFrom<UserRow> for User {
    type Error = LabError;
    fn try_from(r: UserRow) -> LabResult<User> {
        Ok(User {
            id: uuid(&r.id)?,
            login: r.login,
            display_name: r.display_name,
            role: dec(&r.role)?,
            quota: Quota {
                max_vcpus: r.quota_max_vcpus as u32,
                max_memory_mib: r.quota_max_memory_mib as u64,
                max_disk_gib: r.quota_max_disk_gib as u64,
                max_running: r.quota_max_running as u32,
            },
            created_at: parse_ts(&r.created_at)?,
        })
    }
}

pub async fn get_user(db: &Db, id: Uuid) -> LabResult<Option<User>> {
    sqlx::query_as::<_, UserRow>("SELECT * FROM users WHERE id = ?1")
        .bind(id.to_string())
        .fetch_optional(db)
        .await
        .db()?
        .map(User::try_from)
        .transpose()
}

pub async fn get_user_by_login(db: &Db, login: &str) -> LabResult<Option<User>> {
    sqlx::query_as::<_, UserRow>("SELECT * FROM users WHERE login = ?1")
        .bind(login)
        .fetch_optional(db)
        .await
        .db()?
        .map(User::try_from)
        .transpose()
}

/// Find-or-create the user for a Tailscale login; `.1` is true if this call created it.
/// The very first user becomes admin (decided inside one INSERT statement, so two
/// simultaneous first requests can't both win).
pub async fn upsert_user(db: &Db, login: &str, display_name: &str) -> LabResult<(User, bool)> {
    let login = login.trim().to_lowercase();
    if let Some(u) = get_user_by_login(db, &login).await? {
        if u.display_name != display_name && !display_name.is_empty() {
            sqlx::query("UPDATE users SET display_name = ?2, last_seen_at = ?3 WHERE id = ?1")
                .bind(u.id.to_string())
                .bind(display_name)
                .bind(fmt_ts(now()))
                .execute(db)
                .await
                .db()?;
            return Ok((
                User {
                    display_name: display_name.to_owned(),
                    ..u
                },
                false,
            ));
        }
        return Ok((u, false));
    }
    let q = default_quota(db).await?;
    let ts = fmt_ts(now());
    let display = if display_name.is_empty() {
        login.split('@').next().unwrap_or(&login).to_owned()
    } else {
        display_name.to_owned()
    };
    let res = sqlx::query(
        "INSERT INTO users (id, login, display_name, role, quota_max_vcpus, quota_max_memory_mib,
                            quota_max_disk_gib, quota_max_running, created_at, last_seen_at)
         VALUES (?1, ?2, ?3,
                 CASE WHEN EXISTS (SELECT 1 FROM users) THEN 'member' ELSE 'admin' END,
                 ?4, ?5, ?6, ?7, ?8, ?8)
         ON CONFLICT(login) DO NOTHING",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&login)
    .bind(&display)
    .bind(q.max_vcpus as i64)
    .bind(q.max_memory_mib as i64)
    .bind(q.max_disk_gib as i64)
    .bind(q.max_running as i64)
    .bind(ts)
    .execute(db)
    .await
    .db()?;
    let user = get_user_by_login(db, &login)
        .await?
        .ok_or_else(|| LabError::Other("user vanished after insert".into()))?;
    Ok((user, res.rows_affected() == 1))
}

pub async fn list_users(db: &Db) -> LabResult<Vec<User>> {
    sqlx::query_as::<_, UserRow>("SELECT * FROM users ORDER BY created_at")
        .fetch_all(db)
        .await
        .db()?
        .into_iter()
        .map(User::try_from)
        .collect()
}

pub async fn update_user(db: &Db, id: Uuid, role: &Role, quota: &Quota) -> LabResult<()> {
    sqlx::query(
        "UPDATE users SET role = ?2, quota_max_vcpus = ?3, quota_max_memory_mib = ?4,
                          quota_max_disk_gib = ?5, quota_max_running = ?6 WHERE id = ?1",
    )
    .bind(id.to_string())
    .bind(enc(role))
    .bind(quota.max_vcpus as i64)
    .bind(quota.max_memory_mib as i64)
    .bind(quota.max_disk_gib as i64)
    .bind(quota.max_running as i64)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

pub async fn count_admins(db: &Db) -> LabResult<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE role = 'admin'")
        .fetch_one(db)
        .await
        .db()
}

/// The earliest admin: owner of machines the reconciler imports.
pub async fn first_admin(db: &Db) -> LabResult<Option<User>> {
    sqlx::query_as::<_, UserRow>(
        "SELECT * FROM users WHERE role = 'admin' ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(db)
    .await
    .db()?
    .map(User::try_from)
    .transpose()
}

// ---------- machines ----------

#[derive(FromRow)]
struct MachineRow {
    id: String,
    name: String,
    owner_id: String,
    owner_login: String,
    os: String,
    os_variant: String,
    provider: String,
    backend_ref: String,
    state: String,
    vcpus: i64,
    memory_mib: i64,
    disk_gib: i64,
    gpu: bool,
    agent_profile_id: Option<String>,
    agent_installed: bool,
    agent_state: String,
    agent_version: Option<String>,
    ip_address: Option<String>,
    notes: String,
    shared: bool,
    imported: bool,
    created_at: String,
    expires_at: Option<String>,
    state_changed_at: Option<String>,
    disk_used_bytes: Option<i64>,
    #[sqlx(default)]
    archive_path: Option<String>,
    #[sqlx(default)]
    archive_bytes: Option<i64>,
    #[sqlx(default)]
    archived_at: Option<String>,
    #[sqlx(default)]
    archive_snapshots: Option<String>,
    #[sqlx(default)]
    keep_running: bool,
    #[sqlx(default)]
    last_activity_at: Option<String>,
    #[sqlx(default)]
    idle_stopped_hours: Option<i64>,
    #[sqlx(default)]
    network_condition: Option<String>,
    #[sqlx(default)]
    network_error: Option<String>,
}

/// Bytes → GiB, rounded to 0.1.
fn bytes_to_gib(b: i64) -> f64 {
    (b as f64 / (1u64 << 30) as f64 * 10.0).round() / 10.0
}

impl TryFrom<MachineRow> for Machine {
    type Error = LabError;
    fn try_from(r: MachineRow) -> LabResult<Self> {
        Ok(Machine {
            id: uuid(&r.id)?,
            name: r.name,
            owner_id: uuid(&r.owner_id)?,
            owner_login: r.owner_login,
            os: dec(&r.os)?,
            os_variant: r.os_variant,
            provider: dec(&r.provider)?,
            backend_ref: r.backend_ref,
            state: dec(&r.state)?,
            resources: Resources {
                vcpus: r.vcpus as u32,
                memory_mib: r.memory_mib as u64,
                disk_gib: r.disk_gib as u64,
            },
            agent_profile_id: r.agent_profile_id.as_deref().map(uuid).transpose()?,
            agent_installed: r.agent_installed,
            agent_state: dec(&r.agent_state)?,
            agent_version: r.agent_version,
            ip_address: r.ip_address,
            notes: r.notes,
            shared: r.shared,
            gpu: r.gpu,
            imported: r.imported,
            state_changed_at: parse_ts(r.state_changed_at.as_deref().unwrap_or(&r.created_at))?,
            created_at: parse_ts(&r.created_at)?,
            expires_at: r.expires_at.as_deref().map(parse_ts).transpose()?,
            keep_running: r.keep_running,
            last_activity_at: r.last_activity_at.as_deref().map(parse_ts).transpose()?,
            idle_stop_at: None,
            idle_stopped_hours: r.idle_stopped_hours.map(|h| h.max(0) as u32),
            disk_used_gib: r.disk_used_bytes.map(bytes_to_gib),
            archive: match (r.archive_path, r.archived_at) {
                (Some(path), Some(at)) => Some(lab_core::MachineArchive {
                    path,
                    size_bytes: r.archive_bytes.unwrap_or(0).max(0) as u64,
                    archived_at: parse_ts(&at)?,
                    snapshots: r
                        .archive_snapshots
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or_default(),
                }),
                _ => None,
            },
            // Unreadable (a newer labd's condition): treated as normal rather than failing.
            network_condition: r
                .network_condition
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default(),
            network_error: r.network_error,
        })
    }
}

fn machines(rows: Vec<MachineRow>) -> LabResult<Vec<Machine>> {
    rows.into_iter().map(Machine::try_from).collect()
}

/// `owner_login` is ignored: it always comes from the owner's user row.
pub async fn insert_machine(db: &Db, m: &Machine) -> LabResult<()> {
    let res = sqlx::query(
        "INSERT INTO machines (id, name, owner_id, os, os_variant, provider, backend_ref, state,
                               vcpus, memory_mib, disk_gib, gpu, agent_profile_id, agent_installed,
                               ip_address, notes, shared, imported, created_at, expires_at,
                               state_changed_at, agent_state, agent_version, keep_running,
                               last_activity_at, expires_set_at, network_condition)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23,
                 ?24, ?25, CASE WHEN ?20 IS NULL THEN NULL ELSE ?19 END, ?26)",
    )
    .bind(m.id.to_string())
    .bind(&m.name)
    .bind(m.owner_id.to_string())
    .bind(enc(&m.os))
    .bind(&m.os_variant)
    .bind(enc(&m.provider))
    .bind(&m.backend_ref)
    .bind(enc(&m.state))
    .bind(m.resources.vcpus as i64)
    .bind(m.resources.memory_mib as i64)
    .bind(m.resources.disk_gib as i64)
    .bind(m.gpu)
    .bind(m.agent_profile_id.map(|u| u.to_string()))
    .bind(m.agent_installed)
    .bind(&m.ip_address)
    .bind(&m.notes)
    .bind(m.shared)
    .bind(m.imported)
    .bind(fmt_ts(m.created_at))
    .bind(m.expires_at.map(fmt_ts))
    .bind(fmt_ts(m.state_changed_at))
    .bind(enc(&m.agent_state))
    .bind(&m.agent_version)
    .bind(m.keep_running)
    .bind(m.last_activity_at.map(fmt_ts))
    .bind(network_json(&m.network_condition))
    .execute(db)
    .await;
    match res {
        Ok(_) => Ok(()),
        Err(e) if is_unique_violation(&e) => Err(LabError::invalid(
            format!("There's already a machine called \"{}\"", m.name),
            Some("Pick a different name."),
        )),
        Err(e) => Err(internal(e)),
    }
}

pub async fn get_machine(db: &Db, id: Uuid) -> LabResult<Option<Machine>> {
    sqlx::query_as::<_, MachineRow>(
        "SELECT m.*, u.login AS owner_login, a.path AS archive_path, a.size_bytes AS archive_bytes,
                a.archived_at AS archived_at, a.snapshots_json AS archive_snapshots
         FROM machines m JOIN users u ON u.id = m.owner_id
         LEFT JOIN machine_archives a ON a.machine_id = m.id
         WHERE m.id = ?1",
    )
    .bind(id.to_string())
    .fetch_optional(db)
    .await
    .db()?
    .map(Machine::try_from)
    .transpose()
}

pub async fn machine_name_taken(db: &Db, owner: Uuid, name: &str) -> LabResult<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM machines WHERE owner_id = ?1 AND name = ?2 COLLATE NOCASE",
    )
    .bind(owner.to_string())
    .bind(name)
    .fetch_one(db)
    .await
    .db()?;
    Ok(n > 0)
}

pub async fn list_machines(db: &Db) -> LabResult<Vec<Machine>> {
    machines(
        sqlx::query_as::<_, MachineRow>(
            "SELECT m.*, u.login AS owner_login, a.path AS archive_path, a.size_bytes AS archive_bytes,
                a.archived_at AS archived_at, a.snapshots_json AS archive_snapshots
         FROM machines m JOIN users u ON u.id = m.owner_id
         LEFT JOIN machine_archives a ON a.machine_id = m.id
             ORDER BY m.created_at",
        )
        .fetch_all(db)
        .await
        .db()?,
    )
}

pub async fn list_owned_machines(db: &Db, owner: Uuid) -> LabResult<Vec<Machine>> {
    machines(
        sqlx::query_as::<_, MachineRow>(
            "SELECT m.*, u.login AS owner_login, a.path AS archive_path, a.size_bytes AS archive_bytes,
                a.archived_at AS archived_at, a.snapshots_json AS archive_snapshots
         FROM machines m JOIN users u ON u.id = m.owner_id
         LEFT JOIN machine_archives a ON a.machine_id = m.id
             WHERE m.owner_id = ?1 ORDER BY m.created_at",
        )
        .bind(owner.to_string())
        .fetch_all(db)
        .await
        .db()?,
    )
}

pub async fn set_machine_state(
    db: &Db,
    id: Uuid,
    state: &MachineState,
    ip: Option<&str>,
) -> LabResult<()> {
    sqlx::query(
        "UPDATE machines SET ip_address = ?3,
             state_changed_at = CASE WHEN state = ?2 THEN state_changed_at ELSE ?4 END,
             idle_stopped_hours = CASE WHEN ?2 IN ('stopped', 'stopping')
                                       THEN idle_stopped_hours ELSE NULL END,
             state = ?2
         WHERE id = ?1",
    )
    .bind(id.to_string())
    .bind(enc(state))
    .bind(ip)
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Store the best-effort disk usage; `true` if it changed.
pub async fn set_machine_disk_used(db: &Db, id: Uuid, bytes: Option<u64>) -> LabResult<bool> {
    let res = sqlx::query(
        "UPDATE machines SET disk_used_bytes = ?2 WHERE id = ?1 AND disk_used_bytes IS NOT ?2",
    )
    .bind(id.to_string())
    .bind(bytes.map(|b| b as i64))
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() > 0)
}

/// Set (or clear) when a machine deletes itself. Restarts the expiry safety clock
/// (`expires_set_at`) and allows a new warning.
pub async fn set_machine_expiry(db: &Db, id: Uuid, at: Option<OffsetDateTime>) -> LabResult<()> {
    sqlx::query(
        "UPDATE machines SET expires_at = ?2, expires_set_at = ?3, expiry_warned_at = NULL
         WHERE id = ?1",
    )
    .bind(id.to_string())
    .bind(at.map(fmt_ts))
    .bind(at.map(|_| fmt_ts(now())))
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Expiry bookkeeping of one machine (WP-22): `(expires_set_at, expiry_warned_at)`.
/// Rows from before WP-22 count as set when they were created.
pub async fn machine_expiry_meta(
    db: &Db,
    id: Uuid,
) -> LabResult<(Option<OffsetDateTime>, Option<OffsetDateTime>)> {
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT COALESCE(expires_set_at, created_at), expiry_warned_at FROM machines WHERE id = ?1",
    )
    .bind(id.to_string())
    .fetch_optional(db)
    .await
    .db()?;
    let (set, warned) = row.unwrap_or_default();
    Ok((
        set.as_deref().map(parse_ts).transpose()?,
        warned.as_deref().map(parse_ts).transpose()?,
    ))
}

/// Record that the owner was warned about the coming deletion.
pub async fn set_expiry_warned(db: &Db, id: Uuid, at: OffsetDateTime) -> LabResult<()> {
    sqlx::query("UPDATE machines SET expiry_warned_at = ?2 WHERE id = ?1")
        .bind(id.to_string())
        .bind(fmt_ts(at))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// labd is stopping `id` for being idle `hours` (WP-22): the card says so while it's
/// stopped. Cleared by [`set_machine_state`] when it changes to anything but stopping or
/// stopped.
pub async fn set_idle_stopped(db: &Db, id: Uuid, hours: Option<u32>) -> LabResult<()> {
    sqlx::query("UPDATE machines SET idle_stopped_hours = ?2 WHERE id = ?1")
        .bind(id.to_string())
        .bind(hours.map(i64::from))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn set_keep_running(db: &Db, id: Uuid, on: bool) -> LabResult<()> {
    sqlx::query("UPDATE machines SET keep_running = ?2 WHERE id = ?1")
        .bind(id.to_string())
        .bind(on)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Note activity on a machine (restarts its idle clock). `false` if there's no such machine.
pub async fn touch_machine(db: &Db, id: Uuid, at: OffsetDateTime) -> LabResult<bool> {
    let res = sqlx::query("UPDATE machines SET last_activity_at = ?2 WHERE id = ?1")
        .bind(id.to_string())
        .bind(fmt_ts(at))
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected() > 0)
}

/// Audit entry for something labd did on its own (expiry, idle stop): actor `system`.
pub async fn audit_system(
    db: &Db,
    action: &str,
    target_kind: &str,
    target_id: Option<String>,
    detail: serde_json::Value,
) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO audit_log (at, user_id, user_login, action, target_kind, target_id, detail_json)
         VALUES (?1, NULL, 'system', ?2, ?3, ?4, ?5)",
    )
    .bind(fmt_ts(now()))
    .bind(action)
    .bind(target_kind)
    .bind(target_id)
    .bind(detail.to_string())
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// The stored form of a network condition: NULL for normal.
fn network_json(c: &lab_core::NetworkCondition) -> Option<String> {
    (!c.is_normal()).then(|| enc_json(c))
}

fn enc_json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// WP-15: store a machine's network condition (applying it is `crate::netcond`'s job).
pub async fn set_network_condition(
    db: &Db,
    id: Uuid,
    c: &lab_core::NetworkCondition,
) -> LabResult<()> {
    sqlx::query("UPDATE machines SET network_condition = ?2 WHERE id = ?1")
        .bind(id.to_string())
        .bind(network_json(c))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// WP-15: why the condition couldn't be applied (None = fine); `true` if it changed.
pub async fn set_network_error(db: &Db, id: Uuid, error: Option<&str>) -> LabResult<bool> {
    let res = sqlx::query(
        "UPDATE machines SET network_error = ?2 WHERE id = ?1 AND network_error IS NOT ?2",
    )
    .bind(id.to_string())
    .bind(error)
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() > 0)
}

pub async fn set_machine_backend_ref(db: &Db, id: Uuid, backend_ref: &str) -> LabResult<()> {
    sqlx::query("UPDATE machines SET backend_ref = ?2 WHERE id = ?1")
        .bind(id.to_string())
        .bind(backend_ref)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn update_machine_meta(
    db: &Db,
    id: Uuid,
    name: &str,
    notes: &str,
    shared: bool,
) -> LabResult<()> {
    let res = sqlx::query("UPDATE machines SET name = ?2, notes = ?3, shared = ?4 WHERE id = ?1")
        .bind(id.to_string())
        .bind(name)
        .bind(notes)
        .bind(shared)
        .execute(db)
        .await;
    match res {
        Ok(_) => Ok(()),
        Err(e) if is_unique_violation(&e) => Err(LabError::invalid(
            format!("There's already a machine called \"{name}\""),
            Some("Pick a different name."),
        )),
        Err(e) => Err(internal(e)),
    }
}

pub async fn delete_machine(db: &Db, id: Uuid) -> LabResult<()> {
    sqlx::query("DELETE FROM machines WHERE id = ?1")
        .bind(id.to_string())
        .execute(db)
        .await
        .db()?;
    sqlx::query("DELETE FROM snapshot_meta WHERE machine_id = ?1")
        .bind(id.to_string())
        .execute(db)
        .await
        .db()?;
    Ok(())
}

// ---------- archives (WP-18) ----------

/// Record that a machine now lives in the archive at `path` (and mark it archived).
pub async fn set_archive(db: &Db, id: Uuid, a: &lab_core::MachineArchive) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query(
        "INSERT INTO machine_archives (machine_id, path, size_bytes, archived_at, snapshots_json)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(machine_id) DO UPDATE SET path = excluded.path,
             size_bytes = excluded.size_bytes, archived_at = excluded.archived_at,
             snapshots_json = excluded.snapshots_json",
    )
    .bind(id.to_string())
    .bind(&a.path)
    .bind(a.size_bytes as i64)
    .bind(fmt_ts(a.archived_at))
    .bind(serde_json::to_string(&a.snapshots).map_err(internal)?)
    .execute(&mut *tx)
    .await
    .db()?;
    sqlx::query(
        "UPDATE machines SET state = 'archived', state_changed_at = ?2, ip_address = NULL,
                             disk_used_bytes = NULL, idle_stopped_hours = NULL
         WHERE id = ?1",
    )
    .bind(id.to_string())
    .bind(fmt_ts(now()))
    .execute(&mut *tx)
    .await
    .db()?;
    sqlx::query("DELETE FROM snapshot_meta WHERE machine_id = ?1")
        .bind(id.to_string())
        .execute(&mut *tx)
        .await
        .db()?;
    tx.commit().await.db()
}

/// The machine is back from the archive: forget the archive row and set its state.
pub async fn clear_archive(db: &Db, id: Uuid, state: &MachineState) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query("DELETE FROM machine_archives WHERE machine_id = ?1")
        .bind(id.to_string())
        .execute(&mut *tx)
        .await
        .db()?;
    sqlx::query(
        "UPDATE machines SET state = ?2, state_changed_at = ?3, idle_stopped_hours = NULL
         WHERE id = ?1",
    )
    .bind(id.to_string())
    .bind(enc(state))
    .bind(fmt_ts(now()))
    .execute(&mut *tx)
    .await
    .db()?;
    tx.commit().await.db()
}

// ---------- snapshot metadata ----------

/// Remember who took a snapshot (replaces an older record with the same name), the
/// machine's agent state at that moment (restored when going back to it) and whether it was
/// running (going back to it then starts the machine).
pub async fn record_snapshot(db: &Db, machine_id: Uuid, name: &str, by: &str) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO snapshot_meta (machine_id, name, created_by, created_at, agent_state, running)
         VALUES (?1, ?2, ?3, ?4, (SELECT agent_state FROM machines WHERE id = ?1),
                 (SELECT state IN ('running', 'paused', 'starting', 'creating') FROM machines WHERE id = ?1))
         ON CONFLICT(machine_id, name) DO UPDATE SET created_by = excluded.created_by,
             created_at = excluded.created_at, agent_state = excluded.agent_state,
             running = excluded.running",
    )
    .bind(machine_id.to_string())
    .bind(name)
    .bind(by)
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Whether the machine was running when the snapshot was taken through Testlab; None when
/// unknown (taken outside Testlab, or before WP-23).
pub async fn snapshot_was_running(
    db: &Db,
    machine_id: Uuid,
    name: &str,
) -> LabResult<Option<bool>> {
    let v: Option<Option<bool>> =
        sqlx::query_scalar("SELECT running FROM snapshot_meta WHERE machine_id = ?1 AND name = ?2")
            .bind(machine_id.to_string())
            .bind(name)
            .fetch_optional(db)
            .await
            .db()?;
    Ok(v.flatten())
}

/// The agent state recorded with a snapshot (None if it wasn't taken through Testlab).
pub async fn snapshot_agent_state(
    db: &Db,
    machine_id: Uuid,
    name: &str,
) -> LabResult<Option<lab_core::AgentState>> {
    let v: Option<Option<String>> = sqlx::query_scalar(
        "SELECT agent_state FROM snapshot_meta WHERE machine_id = ?1 AND name = ?2",
    )
    .bind(machine_id.to_string())
    .bind(name)
    .fetch_optional(db)
    .await
    .db()?;
    v.flatten().as_deref().map(dec).transpose()
}

/// Set the machine's agent state (and `agent_installed` with it). `version`: None keeps
/// the stored version, Some(v) replaces it.
pub async fn set_agent_state(
    db: &Db,
    id: Uuid,
    state: lab_core::AgentState,
    version: Option<Option<&str>>,
) -> LabResult<()> {
    sqlx::query(
        "UPDATE machines SET agent_state = ?2, agent_installed = ?3,
                agent_version = CASE WHEN ?4 THEN ?5 ELSE agent_version END
         WHERE id = ?1",
    )
    .bind(id.to_string())
    .bind(enc(&state))
    .bind(state == lab_core::AgentState::Installed)
    .bind(version.is_some())
    .bind(version.flatten())
    .execute(db)
    .await
    .db()?;
    Ok(())
}

pub async fn set_agent_profile(db: &Db, id: Uuid, profile: Option<Uuid>) -> LabResult<()> {
    sqlx::query("UPDATE machines SET agent_profile_id = ?2 WHERE id = ?1")
        .bind(id.to_string())
        .bind(profile.map(|p| p.to_string()))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn forget_snapshot(db: &Db, machine_id: Uuid, name: &str) -> LabResult<()> {
    sqlx::query("DELETE FROM snapshot_meta WHERE machine_id = ?1 AND name = ?2")
        .bind(machine_id.to_string())
        .bind(name)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Snapshot name → login of whoever took it through Testlab.
pub async fn snapshot_creators(db: &Db, machine_id: Uuid) -> LabResult<HashMap<String, String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT name, created_by FROM snapshot_meta WHERE machine_id = ?1")
            .bind(machine_id.to_string())
            .fetch_all(db)
            .await
            .db()?;
    Ok(rows.into_iter().collect())
}

// ---------- jobs ----------

#[derive(FromRow)]
struct JobRow {
    id: String,
    kind: String,
    state: String,
    machine_id: Option<String>,
    user_id: String,
    message: String,
    progress: Option<f64>,
    eta_seconds: Option<i64>,
    error_json: Option<String>,
    created_at: String,
    updated_at: String,
    steps_json: String,
    step_index: Option<i64>,
    step_label: Option<String>,
}

impl TryFrom<JobRow> for Job {
    type Error = LabError;
    fn try_from(r: JobRow) -> LabResult<Job> {
        let steps: Vec<String> = serde_json::from_str(&r.steps_json).unwrap_or_default();
        Ok(Job {
            id: uuid(&r.id)?,
            kind: dec(&r.kind)?,
            state: dec(&r.state)?,
            machine_id: r.machine_id.as_deref().map(uuid).transpose()?,
            user_id: uuid(&r.user_id)?,
            message: r.message,
            progress: r.progress.map(|p| p as f32),
            eta_seconds: r.eta_seconds.map(|e| e as u64),
            step_count: (!steps.is_empty()).then_some(steps.len() as u32),
            steps,
            step_index: r.step_index.map(|i| i as u32),
            step_label: r.step_label,
            error: r
                .error_json
                .as_deref()
                .map(serde_json::from_str::<ApiError>)
                .transpose()
                .map_err(internal)?,
            created_at: parse_ts(&r.created_at)?,
            updated_at: parse_ts(&r.updated_at)?,
        })
    }
}

pub async fn insert_job(db: &Db, job: &Job) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO jobs (id, kind, state, machine_id, user_id, message, progress, eta_seconds,
                           error_json, created_at, updated_at, steps_json, step_index, step_label)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )
    .bind(job.id.to_string())
    .bind(enc(&job.kind))
    .bind(enc(&job.state))
    .bind(job.machine_id.map(|u| u.to_string()))
    .bind(job.user_id.to_string())
    .bind(&job.message)
    .bind(job.progress.map(f64::from))
    .bind(job.eta_seconds.map(|e| e as i64))
    .bind(
        job.error
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(internal)?,
    )
    .bind(fmt_ts(job.created_at))
    .bind(fmt_ts(job.updated_at))
    .bind(serde_json::to_string(&job.steps).map_err(internal)?)
    .bind(job.step_index.map(i64::from))
    .bind(&job.step_label)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Persist the mutable fields of a job (state, message, progress, eta, error).
pub async fn update_job(db: &Db, job: &Job) -> LabResult<()> {
    update_job_logged(db, job, None).await
}

/// [`update_job`] plus, if `line` is given, a line in its log ([`append_job_log`]): one
/// transaction, so one commit (WP-25: job progress is the busiest write path).
pub async fn update_job_logged(db: &Db, job: &Job, line: Option<&str>) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query(
        "UPDATE jobs SET state = ?2, message = ?3, progress = ?4, eta_seconds = ?5,
                         error_json = ?6, updated_at = ?7, steps_json = ?8, step_index = ?9,
                         step_label = ?10 WHERE id = ?1",
    )
    .bind(job.id.to_string())
    .bind(enc(&job.state))
    .bind(&job.message)
    .bind(job.progress.map(f64::from))
    .bind(job.eta_seconds.map(|e| e as i64))
    .bind(
        job.error
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(internal)?,
    )
    .bind(fmt_ts(job.updated_at))
    .bind(serde_json::to_string(&job.steps).map_err(internal)?)
    .bind(job.step_index.map(i64::from))
    .bind(&job.step_label)
    .execute(&mut *tx)
    .await
    .db()?;
    if let Some(line) = line {
        add_job_log_line(&mut tx, job.id, job.updated_at, line).await?;
    }
    tx.commit().await.db()
}

/// Lines kept per job; older ones are dropped.
pub const JOB_LOG_CAP: i64 = 500;

pub async fn append_job_log(
    db: &Db,
    job_id: Uuid,
    at: OffsetDateTime,
    message: &str,
) -> LabResult<()> {
    // One transaction (one commit) for the line and the trim.
    let mut tx = db.begin().await.db()?;
    add_job_log_line(&mut tx, job_id, at, message).await?;
    tx.commit().await.db()
}

async fn add_job_log_line(
    conn: &mut sqlx::SqliteConnection,
    job_id: Uuid,
    at: OffsetDateTime,
    message: &str,
) -> LabResult<()> {
    let id = job_id.to_string();
    sqlx::query("INSERT INTO job_log (job_id, at, message) VALUES (?1, ?2, ?3)")
        .bind(&id)
        .bind(fmt_ts(at))
        .bind(message)
        .execute(&mut *conn)
        .await
        .db()?;
    sqlx::query(
        "DELETE FROM job_log WHERE job_id = ?1 AND id <= (
             SELECT id FROM job_log WHERE job_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2)",
    )
    .bind(&id)
    .bind(JOB_LOG_CAP)
    .execute(&mut *conn)
    .await
    .db()?;
    Ok(())
}

/// The last `limit` lines of a job's log, oldest first.
pub async fn job_log(db: &Db, job_id: Uuid, limit: u32) -> LabResult<Vec<JobLogLine>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT at, message FROM (
             SELECT id, at, message FROM job_log WHERE job_id = ?1 ORDER BY id DESC LIMIT ?2
         ) ORDER BY id",
    )
    .bind(job_id.to_string())
    .bind(limit as i64)
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(|(at, message)| {
            Ok(JobLogLine {
                at: parse_ts(&at)?,
                message,
            })
        })
        .collect()
}

pub async fn get_job(db: &Db, id: Uuid) -> LabResult<Option<Job>> {
    sqlx::query_as::<_, JobRow>("SELECT * FROM jobs WHERE id = ?1")
        .bind(id.to_string())
        .fetch_optional(db)
        .await
        .db()?
        .map(Job::try_from)
        .transpose()
}

/// Newest first. `machine_id` filters to one machine.
pub async fn list_jobs(db: &Db, machine_id: Option<Uuid>, limit: u32) -> LabResult<Vec<Job>> {
    sqlx::query_as::<_, JobRow>(
        "SELECT * FROM jobs WHERE (?1 IS NULL OR machine_id = ?1)
         ORDER BY created_at DESC LIMIT ?2",
    )
    .bind(machine_id.map(|u| u.to_string()))
    .bind(limit as i64)
    .fetch_all(db)
    .await
    .db()?
    .into_iter()
    .map(Job::try_from)
    .collect()
}

/// Jobs a member may see (started by them, or on any machine: everyone sees every machine,
/// ADR-0002 #2), newest first. The filter runs before the LIMIT so members always get
/// `limit` rows.
pub async fn list_jobs_visible(
    db: &Db,
    user: Uuid,
    machine_id: Option<Uuid>,
    limit: u32,
) -> LabResult<Vec<Job>> {
    sqlx::query_as::<_, JobRow>(
        "SELECT * FROM jobs
         WHERE (?1 IS NULL OR machine_id = ?1)
           AND (user_id = ?2 OR machine_id IS NOT NULL)
         ORDER BY created_at DESC LIMIT ?3",
    )
    .bind(machine_id.map(|u| u.to_string()))
    .bind(user.to_string())
    .bind(limit as i64)
    .fetch_all(db)
    .await
    .db()?
    .into_iter()
    .map(Job::try_from)
    .collect()
}

/// At startup: anything still queued/running was interrupted by a restart.
pub async fn fail_interrupted_jobs(db: &Db) -> LabResult<u64> {
    let err = ApiError {
        code: "interrupted".into(),
        message: "This job was interrupted".into(),
        hint: Some("labd restarted during this job — try again".into()),
        field: None,
    };
    let res = sqlx::query(
        "UPDATE jobs SET state = 'failed', error_json = ?1, updated_at = ?2,
                         message = 'Interrupted by a labd restart'
         WHERE state IN ('running', 'queued')",
    )
    .bind(serde_json::to_string(&err).map_err(internal)?)
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected())
}

/// Mark a job that has no task any more (see [`crate::jobs::JobManager::reap_orphans`])
/// failed, if it is still queued/running. Returns it as stored.
pub async fn fail_orphaned_job(db: &Db, id: Uuid) -> LabResult<Option<Job>> {
    let err = ApiError {
        code: "interrupted".into(),
        message: "This job stopped unexpectedly".into(),
        hint: Some(
            "Nothing is working on it any more, so the machine was freed. Try again.".into(),
        ),
        field: None,
    };
    sqlx::query(
        "UPDATE jobs SET state = 'failed', error_json = ?2, updated_at = ?3,
                         message = 'Stopped unexpectedly'
         WHERE id = ?1 AND state IN ('running', 'queued')",
    )
    .bind(id.to_string())
    .bind(serde_json::to_string(&err).map_err(internal)?)
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .db()?;
    get_job(db, id).await
}

// ---------- audit ----------

#[derive(FromRow)]
struct AuditRow {
    id: i64,
    at: String,
    user_id: Option<String>,
    user_login: String,
    action: String,
    target_kind: String,
    target_id: Option<String>,
    detail_json: String,
}

pub async fn audit(
    db: &Db,
    user: Option<&User>,
    action: &str,
    target_kind: &str,
    target_id: Option<String>,
    detail: serde_json::Value,
) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO audit_log (at, user_id, user_login, action, target_kind, target_id, detail_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .bind(fmt_ts(now()))
    .bind(user.map(|u| u.id.to_string()))
    .bind(user.map(|u| u.login.as_str()).unwrap_or("labd"))
    .bind(action)
    .bind(target_kind)
    .bind(target_id)
    .bind(detail.to_string())
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Audit entries deleted per transaction by [`delete_audit_before`].
pub const AUDIT_PRUNE_BATCH: i64 = 500;

/// Delete audit entries from before `cutoff` (the retention pass); returns how many.
/// In batches of [`AUDIT_PRUNE_BATCH`], each its own short write, so a big first prune
/// (e.g. after the retention was shortened) never holds the write lock for long.
pub async fn delete_audit_before(db: &Db, cutoff: OffsetDateTime) -> LabResult<u64> {
    let cutoff = fmt_ts(cutoff);
    let mut total = 0;
    loop {
        let r = sqlx::query(
            "DELETE FROM audit_log WHERE id IN (
                 SELECT id FROM audit_log WHERE at < ?1 ORDER BY at LIMIT ?2)",
        )
        .bind(&cutoff)
        .bind(AUDIT_PRUNE_BATCH)
        .execute(db)
        .await
        .db()?;
        total += r.rows_affected();
        if r.rows_affected() < AUDIT_PRUNE_BATCH as u64 {
            return Ok(total);
        }
        tokio::task::yield_now().await;
    }
}

/// Newest first, optionally only entries about one target id.
pub async fn list_audit(
    db: &Db,
    target_id: Option<&str>,
    limit: u32,
) -> LabResult<Vec<AuditEntry>> {
    sqlx::query_as::<_, AuditRow>(
        "SELECT * FROM audit_log WHERE (?1 IS NULL OR target_id = ?1) ORDER BY id DESC LIMIT ?2",
    )
    .bind(target_id)
    .bind(limit as i64)
    .fetch_all(db)
    .await
    .db()?
    .into_iter()
    .map(|r| {
        Ok(AuditEntry {
            id: r.id,
            at: parse_ts(&r.at)?,
            user_id: r.user_id.as_deref().map(uuid).transpose()?,
            user_login: r.user_login,
            action: r.action,
            target_kind: r.target_kind,
            target_id: r.target_id,
            detail: serde_json::from_str(&r.detail_json).unwrap_or(serde_json::Value::Null),
        })
    })
    .collect()
}

// Keep the compiler honest that every enum we store round-trips.
#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::{JobKind, JobState, OsFamily, ProviderKind};

    #[test]
    fn enums_round_trip() {
        for s in [
            MachineState::Creating,
            MachineState::Running,
            MachineState::Error,
        ] {
            assert_eq!(dec::<MachineState>(&enc(&s)).unwrap(), s);
        }
        assert_eq!(enc(&OsFamily::ChromeOs), "chrome_os");
        assert_eq!(enc(&ProviderKind::Libvirt), "libvirt");
        assert_eq!(enc(&JobKind::CreateMachine), "create_machine");
        assert_eq!(enc(&JobState::Running), "running");
        assert_eq!(enc(&Role::Admin), "admin");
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
