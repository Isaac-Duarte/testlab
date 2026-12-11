//! Machine record persistence (`machines` table).

use lab_core::{LabError, LabResult, Machine, MachineState, Resources};
use serde::Serialize;
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::nodes::LOCAL_NODE_ID;
use super::{Db, DbExt, dec, enc, fmt_ts, is_unique_violation, now, parse_ts, uuid};
use crate::error::internal;

/// Machine record accompanied by controller-side distributed node & recovery metadata
/// (`node_id`, `setup_incomplete`, `restore_target_node_id`).
#[derive(Debug, Clone)]
pub struct MachineWithNode {
    pub machine: Machine,
    pub node_id: String,
    pub setup_incomplete: bool,
    pub restore_target_node_id: Option<String>,
}

#[derive(FromRow)]
struct MachineRow {
    id: String,
    name: String,
    owner_id: String,
    owner_login: String,
    os: String,
    os_variant: String,
    provider: String,
    node_id: String,
    #[sqlx(default)]
    node_name: Option<String>,
    backend_ref: String,
    state: String,
    vcpus: i64,
    memory_mib: i64,
    disk_gib: i64,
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
    #[sqlx(default)]
    forked_from_machine_id: Option<String>,
    #[sqlx(default)]
    forked_from_machine_name: Option<String>,
    #[sqlx(default)]
    forked_from_snapshot: Option<String>,
    #[sqlx(default)]
    setup_incomplete: bool,
    #[sqlx(default)]
    restore_target_node_id: Option<String>,
}

/// Bytes -> GiB, rounded to 0.1.
fn bytes_to_gib(b: i64) -> f64 {
    (b as f64 / (1u64 << 30) as f64 * 10.0).round() / 10.0
}

impl TryFrom<MachineRow> for MachineWithNode {
    type Error = LabError;
    fn try_from(r: MachineRow) -> LabResult<Self> {
        let node_id = r.node_id;
        let node_name = r.node_name.unwrap_or_else(|| node_id.clone());
        let setup_incomplete = r.setup_incomplete;
        let restore_target_node_id = r.restore_target_node_id;
        let machine = Machine {
            id: uuid(&r.id)?,
            name: r.name,
            owner_id: uuid(&r.owner_id)?,
            owner_login: r.owner_login,
            os: dec(&r.os)?,
            os_variant: r.os_variant,
            provider: dec(&r.provider)?,
            node_id: node_id.clone(),
            node_name,
            backend_ref: r.backend_ref,
            state: dec(&r.state)?,
            resources: Resources {
                vcpus: r.vcpus as u32,
                memory_mib: r.memory_mib as u64,
                disk_gib: r.disk_gib as u64,
            },
            packs: Vec::new(),
            ip_address: r.ip_address,
            notes: r.notes,
            shared: r.shared,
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
            // Unreadable condition (e.g. written by a newer labd) falls back to normal.
            network_condition: r
                .network_condition
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default(),
            network_error: r.network_error,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: r.forked_from_machine_id.as_deref().map(uuid).transpose()?,
            forked_from_machine_name: r.forked_from_machine_name,
            forked_from_snapshot: r.forked_from_snapshot,
        };
        Ok(Self {
            machine,
            node_id,
            setup_incomplete,
            restore_target_node_id,
        })
    }
}

impl TryFrom<MachineRow> for Machine {
    type Error = LabError;
    fn try_from(r: MachineRow) -> LabResult<Self> {
        Ok(MachineWithNode::try_from(r)?.machine)
    }
}

fn machines(rows: Vec<MachineRow>) -> LabResult<Vec<Machine>> {
    rows.into_iter().map(Machine::try_from).collect()
}

/// The stored form of a network condition: `NULL` for normal.
fn network_json(c: &lab_core::NetworkCondition) -> Option<String> {
    (!c.is_normal()).then(|| enc_json(c))
}

fn enc_json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// Insert a machine row assigned to the default local node (`"local"`).
///
/// Use [`insert_machine_on_node`] whenever placing a machine on a specific compute node.
pub async fn insert_machine(db: &Db, m: &Machine) -> LabResult<()> {
    insert_machine_on_node(db, m, LOCAL_NODE_ID).await
}

/// Insert a machine row assigned to `node_id`; `owner_login` is ignored and resolved via the
/// `users` join on read.
pub async fn insert_machine_on_node(db: &Db, m: &Machine, node_id: &str) -> LabResult<()> {
    let res = sqlx::query(
        "INSERT INTO machines (id, name, owner_id, os, os_variant, provider, node_id, backend_ref, state,
                               vcpus, memory_mib, disk_gib,
                               ip_address, notes, shared, imported, created_at, expires_at,
                               state_changed_at, keep_running,
                               last_activity_at, expires_set_at, network_condition,
                               forked_from_machine_id, forked_from_machine_name, forked_from_snapshot)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20,
                 $21, CASE WHEN $18::text IS NULL THEN NULL ELSE $17 END, $22, $23, $24, $25)",
    )
    .bind(m.id.to_string())
    .bind(&m.name)
    .bind(m.owner_id.to_string())
    .bind(enc(&m.os)?)
    .bind(&m.os_variant)
    .bind(enc(&m.provider)?)
    .bind(node_id)
    .bind(&m.backend_ref)
    .bind(enc(&m.state)?)
    .bind(i64::from(m.resources.vcpus))
    .bind(m.resources.memory_mib as i64)
    .bind(m.resources.disk_gib as i64)
    .bind(&m.ip_address)
    .bind(&m.notes)
    .bind(m.shared)
    .bind(m.imported)
    .bind(fmt_ts(m.created_at))
    .bind(m.expires_at.map(fmt_ts))
    .bind(fmt_ts(m.state_changed_at))
    .bind(m.keep_running)
    .bind(m.last_activity_at.map(fmt_ts))
    .bind(network_json(&m.network_condition))
    .bind(m.forked_from_machine_id.map(|u| u.to_string()))
    .bind(&m.forked_from_machine_name)
    .bind(&m.forked_from_snapshot)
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
    Ok(get_machine_with_node(db, id).await?.map(|mw| mw.machine))
}

pub async fn get_machine_with_node(db: &Db, id: Uuid) -> LabResult<Option<MachineWithNode>> {
    let mut mw = sqlx::query_as::<_, MachineRow>(
        "SELECT m.*, u.login AS owner_login, n.name AS node_name, a.path AS archive_path, a.size_bytes AS archive_bytes,
                a.archived_at AS archived_at, a.snapshots_json AS archive_snapshots
         FROM machines m JOIN users u ON u.id = m.owner_id
         LEFT JOIN nodes n ON n.id = m.node_id
         LEFT JOIN machine_archives a ON a.machine_id = m.id
         WHERE m.id = $1",
    )
    .bind(id.to_string())
    .fetch_optional(db)
    .await
    .db()?
    .map(MachineWithNode::try_from)
    .transpose()?;
    if let Some(ref mut item) = mw {
        item.machine.packs = crate::packs::store::list_machine_pack_summaries(db, id).await?;
    }
    Ok(mw)
}

pub async fn machine_node_id(db: &Db, id: Uuid) -> LabResult<Option<String>> {
    sqlx::query_scalar("SELECT node_id FROM machines WHERE id = $1")
        .bind(id.to_string())
        .fetch_optional(db)
        .await
        .db()
}

pub async fn set_machine_node_id(db: &Db, id: Uuid, node_id: &str) -> LabResult<()> {
    sqlx::query("UPDATE machines SET node_id = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(node_id)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn set_machine_setup_incomplete(db: &Db, id: Uuid, incomplete: bool) -> LabResult<()> {
    sqlx::query("UPDATE machines SET setup_incomplete = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(incomplete)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn is_machine_setup_incomplete(db: &Db, id: Uuid) -> LabResult<bool> {
    let val: Option<bool> =
        sqlx::query_scalar("SELECT setup_incomplete FROM machines WHERE id = $1")
            .bind(id.to_string())
            .fetch_optional(db)
            .await
            .db()?;
    Ok(val.unwrap_or(false))
}

pub async fn set_machine_restore_target(
    db: &Db,
    id: Uuid,
    target_node_id: Option<&str>,
) -> LabResult<()> {
    sqlx::query("UPDATE machines SET restore_target_node_id = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(target_node_id)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn get_machine_restore_target(db: &Db, id: Uuid) -> LabResult<Option<String>> {
    let val: Option<Option<String>> =
        sqlx::query_scalar("SELECT restore_target_node_id FROM machines WHERE id = $1")
            .bind(id.to_string())
            .fetch_optional(db)
            .await
            .db()?;
    Ok(val.flatten())
}

pub async fn machine_name_taken(db: &Db, owner: Uuid, name: &str) -> LabResult<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM machines WHERE owner_id = $1 AND LOWER(name) = LOWER($2)",
    )
    .bind(owner.to_string())
    .bind(name)
    .fetch_one(db)
    .await
    .db()?;
    Ok(n > 0)
}

pub async fn list_machines(db: &Db) -> LabResult<Vec<Machine>> {
    let mut list = machines(
        sqlx::query_as::<_, MachineRow>(
            "SELECT m.*, u.login AS owner_login, n.name AS node_name, a.path AS archive_path, a.size_bytes AS archive_bytes,
                a.archived_at AS archived_at, a.snapshots_json AS archive_snapshots
         FROM machines m JOIN users u ON u.id = m.owner_id
         LEFT JOIN nodes n ON n.id = m.node_id
         LEFT JOIN machine_archives a ON a.machine_id = m.id
             ORDER BY m.created_at",
        )
        .fetch_all(db)
        .await
        .db()?,
    )?;
    let mut pack_map = crate::packs::store::list_all_machine_pack_summaries(db).await?;
    for m in &mut list {
        if let Some(packs) = pack_map.remove(&m.id) {
            m.packs = packs;
        }
    }
    Ok(list)
}

pub async fn list_machines_with_nodes(db: &Db) -> LabResult<Vec<MachineWithNode>> {
    let mut list: Vec<MachineWithNode> = sqlx::query_as::<_, MachineRow>(
        "SELECT m.*, u.login AS owner_login, n.name AS node_name, a.path AS archive_path, a.size_bytes AS archive_bytes,
                a.archived_at AS archived_at, a.snapshots_json AS archive_snapshots
         FROM machines m JOIN users u ON u.id = m.owner_id
         LEFT JOIN nodes n ON n.id = m.node_id
         LEFT JOIN machine_archives a ON a.machine_id = m.id
         ORDER BY m.created_at",
    )
    .fetch_all(db)
    .await
    .db()?
    .into_iter()
    .map(MachineWithNode::try_from)
    .collect::<LabResult<Vec<_>>>()?;
    let mut pack_map = crate::packs::store::list_all_machine_pack_summaries(db).await?;
    for mw in &mut list {
        if let Some(packs) = pack_map.remove(&mw.machine.id) {
            mw.machine.packs = packs;
        }
    }
    Ok(list)
}

pub async fn list_owned_machines(db: &Db, owner: Uuid) -> LabResult<Vec<Machine>> {
    let mut list = machines(
        sqlx::query_as::<_, MachineRow>(
            "SELECT m.*, u.login AS owner_login, n.name AS node_name, a.path AS archive_path, a.size_bytes AS archive_bytes,
                a.archived_at AS archived_at, a.snapshots_json AS archive_snapshots
         FROM machines m JOIN users u ON u.id = m.owner_id
         LEFT JOIN nodes n ON n.id = m.node_id
         LEFT JOIN machine_archives a ON a.machine_id = m.id
             WHERE m.owner_id = $1 ORDER BY m.created_at",
        )
        .bind(owner.to_string())
        .fetch_all(db)
        .await
        .db()?,
    )?;
    let mut pack_map = crate::packs::store::list_all_machine_pack_summaries(db).await?;
    for m in &mut list {
        if let Some(packs) = pack_map.remove(&m.id) {
            m.packs = packs;
        }
    }
    Ok(list)
}

pub async fn list_machines_on_node(db: &Db, node_id: &str) -> LabResult<Vec<Machine>> {
    let mut list = machines(
        sqlx::query_as::<_, MachineRow>(
            "SELECT m.*, u.login AS owner_login, n.name AS node_name, a.path AS archive_path, a.size_bytes AS archive_bytes,
                a.archived_at AS archived_at, a.snapshots_json AS archive_snapshots
         FROM machines m JOIN users u ON u.id = m.owner_id
         LEFT JOIN nodes n ON n.id = m.node_id
         LEFT JOIN machine_archives a ON a.machine_id = m.id
             WHERE m.node_id = $1 ORDER BY m.created_at",
        )
        .bind(node_id)
        .fetch_all(db)
        .await
        .db()?,
    )?;
    let mut pack_map = crate::packs::store::list_all_machine_pack_summaries(db).await?;
    for m in &mut list {
        if let Some(packs) = pack_map.remove(&m.id) {
            m.packs = packs;
        }
    }
    Ok(list)
}

/// Count how many machines are assigned to `node_id`.
pub async fn count_machines_on_node(db: &Db, node_id: &str) -> LabResult<u64> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM machines WHERE node_id = $1")
        .bind(node_id)
        .fetch_one(db)
        .await
        .db()?;
    Ok(n.max(0) as u64)
}

pub async fn set_machine_state(
    db: &Db,
    id: Uuid,
    state: &MachineState,
    ip: Option<&str>,
) -> LabResult<()> {
    sqlx::query(
        "UPDATE machines SET ip_address = $3,
             state_changed_at = CASE WHEN state = $2 THEN state_changed_at ELSE $4 END,
             idle_stopped_hours = CASE WHEN $2 IN ('stopped', 'stopping', 'hibernated')
                                       THEN idle_stopped_hours ELSE NULL END,
             state = $2
         WHERE id = $1",
    )
    .bind(id.to_string())
    .bind(enc(state)?)
    .bind(ip)
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Store best-effort disk usage; returns `true` if the stored value changed.
pub async fn set_machine_disk_used(db: &Db, id: Uuid, bytes: Option<u64>) -> LabResult<bool> {
    let res = sqlx::query(
        "UPDATE machines SET disk_used_bytes = $2 WHERE id = $1 AND disk_used_bytes IS DISTINCT FROM $2",
    )
    .bind(id.to_string())
    .bind(bytes.map(|b| b as i64))
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() > 0)
}

/// Set (or clear) when a machine deletes itself. Restarts the expiry safety clock
/// (`expires_set_at`) and allows a fresh warning.
pub async fn set_machine_expiry(db: &Db, id: Uuid, at: Option<OffsetDateTime>) -> LabResult<()> {
    sqlx::query(
        "UPDATE machines SET expires_at = $2, expires_set_at = $3, expiry_warned_at = NULL
         WHERE id = $1",
    )
    .bind(id.to_string())
    .bind(at.map(fmt_ts))
    .bind(at.map(|_| fmt_ts(now())))
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Expiry bookkeeping of one machine: `(expires_set_at, expiry_warned_at)`.
/// Older rows without `expires_set_at` fall back to `created_at`.
pub async fn machine_expiry_meta(
    db: &Db,
    id: Uuid,
) -> LabResult<(Option<OffsetDateTime>, Option<OffsetDateTime>)> {
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT COALESCE(expires_set_at, created_at), expiry_warned_at FROM machines WHERE id = $1",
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

/// Record that the owner was warned about upcoming automatic deletion.
pub async fn set_expiry_warned(db: &Db, id: Uuid, at: OffsetDateTime) -> LabResult<()> {
    sqlx::query("UPDATE machines SET expiry_warned_at = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(fmt_ts(at))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Record that `labd` is stopping `id` after `hours` of idleness; cleared by
/// [`set_machine_state`] when the machine leaves `stopping`/`stopped`.
pub async fn set_idle_stopped(db: &Db, id: Uuid, hours: Option<u32>) -> LabResult<()> {
    sqlx::query("UPDATE machines SET idle_stopped_hours = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(hours.map(i64::from))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn set_keep_running(db: &Db, id: Uuid, on: bool) -> LabResult<()> {
    sqlx::query("UPDATE machines SET keep_running = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(on)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Note activity on a machine (restarts its idle clock). Returns `false` if no row matched.
pub async fn touch_machine(db: &Db, id: Uuid, at: OffsetDateTime) -> LabResult<bool> {
    let res = sqlx::query("UPDATE machines SET last_activity_at = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(fmt_ts(at))
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected() > 0)
}

/// Store a machine's desired network condition (applying it is [`crate::netcond`]'s job).
pub async fn set_network_condition(
    db: &Db,
    id: Uuid,
    c: &lab_core::NetworkCondition,
) -> LabResult<()> {
    sqlx::query("UPDATE machines SET network_condition = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(network_json(c))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Store why a network condition could not be applied (`None` clears it); returns `true` if changed.
pub async fn set_network_error(db: &Db, id: Uuid, error: Option<&str>) -> LabResult<bool> {
    let res = sqlx::query(
        "UPDATE machines SET network_error = $2 WHERE id = $1 AND network_error IS DISTINCT FROM $2",
    )
    .bind(id.to_string())
    .bind(error)
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() > 0)
}

pub async fn set_machine_backend_ref(db: &Db, id: Uuid, backend_ref: &str) -> LabResult<()> {
    sqlx::query("UPDATE machines SET backend_ref = $2 WHERE id = $1")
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
    let res = sqlx::query("UPDATE machines SET name = $2, notes = $3, shared = $4 WHERE id = $1")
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
    sqlx::query("DELETE FROM machines WHERE id = $1")
        .bind(id.to_string())
        .execute(db)
        .await
        .db()?;
    sqlx::query("DELETE FROM snapshot_meta WHERE machine_id = $1")
        .bind(id.to_string())
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Update a machine's stored vCPUs, memory, disk size, and whether guest partition
/// expansion is still pending for its next boot.
pub async fn update_machine_resources(
    db: &Db,
    id: Uuid,
    resources: &Resources,
    disk_expand_pending: bool,
) -> LabResult<()> {
    sqlx::query(
        "UPDATE machines SET vcpus = $2, memory_mib = $3, disk_gib = $4, disk_expand_pending = $5
         WHERE id = $1",
    )
    .bind(id.to_string())
    .bind(i64::from(resources.vcpus))
    .bind(resources.memory_mib as i64)
    .bind(resources.disk_gib as i64)
    .bind(disk_expand_pending)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Whether this machine's virtual disk grew and its guest partition/filesystem still needs
/// expanding inside the guest.
pub async fn get_disk_expand_pending(db: &Db, id: Uuid) -> LabResult<bool> {
    let pending: Option<bool> =
        sqlx::query_scalar("SELECT disk_expand_pending FROM machines WHERE id = $1")
            .bind(id.to_string())
            .fetch_optional(db)
            .await
            .db()?;
    Ok(pending.unwrap_or(false))
}

/// Set or clear the `disk_expand_pending` flag on a machine.
pub async fn set_disk_expand_pending(db: &Db, id: Uuid, pending: bool) -> LabResult<()> {
    sqlx::query("UPDATE machines SET disk_expand_pending = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(pending)
        .execute(db)
        .await
        .db()?;
    Ok(())
}
