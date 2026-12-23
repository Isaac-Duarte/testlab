//! Machine record persistence (`machines` table).

use std::collections::HashMap;

use lab_core::{
    AttachedMedia, LabError, LabResult, Machine, MachineHardwareConfig, MachineShare,
    MachineShareAccess, MachineShareInput, MachineState, MachineVisibility, Resources,
};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use super::nodes::LOCAL_NODE_ID;
use super::{Db, DbExt, dec, enc, is_unique_violation, now};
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
    id: Uuid,
    name: String,
    owner_id: Uuid,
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
    created_at: OffsetDateTime,
    expires_at: Option<OffsetDateTime>,
    state_changed_at: OffsetDateTime,
    disk_used_bytes: Option<i64>,
    #[sqlx(default)]
    archive_path: Option<String>,
    #[sqlx(default)]
    archive_bytes: Option<i64>,
    #[sqlx(default)]
    archived_at: Option<OffsetDateTime>,
    #[sqlx(default)]
    archive_snapshots: Option<Json<Vec<String>>>,
    #[sqlx(default)]
    keep_running: bool,
    #[sqlx(default)]
    last_activity_at: Option<OffsetDateTime>,
    #[sqlx(default)]
    idle_stopped_hours: Option<i64>,
    #[sqlx(default)]
    network_condition: Option<serde_json::Value>,
    #[sqlx(default)]
    network_error: Option<String>,
    #[sqlx(default)]
    forked_from_machine_id: Option<Uuid>,
    #[sqlx(default)]
    forked_from_machine_name: Option<String>,
    #[sqlx(default)]
    forked_from_snapshot: Option<String>,
    #[sqlx(default)]
    setup_incomplete: bool,
    #[sqlx(default)]
    restore_target_node_id: Option<String>,
    #[sqlx(default)]
    iso_boot: bool,
    #[sqlx(default)]
    hardware_json: Option<serde_json::Value>,
    #[sqlx(default)]
    thermal_config: Option<serde_json::Value>,
    #[sqlx(default)]
    battery_json: Option<serde_json::Value>,
    #[sqlx(default)]
    wifi_json: Option<serde_json::Value>,
    #[sqlx(default)]
    visibility: Option<String>,
    #[sqlx(default)]
    group_id: Option<Uuid>,
    #[sqlx(default)]
    group_name: Option<String>,
    #[sqlx(default)]
    tags: Option<Json<Vec<String>>>,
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
        let visibility = match r.visibility.as_deref() {
            Some(v) => dec(v)?,
            None => {
                if r.shared {
                    MachineVisibility::Everyone
                } else {
                    MachineVisibility::Private
                }
            }
        };
        let shared = r.shared || visibility != MachineVisibility::Private;
        let machine = Machine {
            id: r.id,
            name: r.name,
            owner_id: r.owner_id,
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
            shared,
            imported: r.imported,
            state_changed_at: r.state_changed_at,
            created_at: r.created_at,
            expires_at: r.expires_at,
            keep_running: r.keep_running,
            last_activity_at: r.last_activity_at,
            idle_stop_at: None,
            idle_stopped_hours: r.idle_stopped_hours.map(|h| h.max(0) as u32),
            disk_used_gib: r.disk_used_bytes.map(bytes_to_gib),
            archive: match (r.archive_path, r.archived_at) {
                (Some(path), Some(at)) => Some(lab_core::MachineArchive {
                    path,
                    size_bytes: r.archive_bytes.unwrap_or(0).max(0) as u64,
                    archived_at: at,
                    snapshots: r.archive_snapshots.map(|s| s.0).unwrap_or_default(),
                }),
                _ => None,
            },
            // Unreadable condition (e.g. written by a newer labd) falls back to normal.
            network_condition: r
                .network_condition
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
            network_error: r.network_error,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: r.forked_from_machine_id,
            forked_from_machine_name: r.forked_from_machine_name,
            forked_from_snapshot: r.forked_from_snapshot,
            iso_boot: r.iso_boot,
            attached_media: Vec::new(),
            hardware: r.hardware_json.and_then(|v| serde_json::from_value(v).ok()),
            thermal: r
                .thermal_config
                .and_then(|v| serde_json::from_value(v).ok()),
            battery: r.battery_json.and_then(|v| serde_json::from_value(v).ok()),
            wifi: r.wifi_json.and_then(|v| serde_json::from_value(v).ok()),
            visibility,
            group_id: r.group_id,
            group_name: r.group_name,
            tags: r.tags.map(|t| t.0).unwrap_or_default(),
            shares: Vec::new(),
            can_control: false,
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

macro_rules! machine_select {
    ($tail:literal) => {
        concat!(
            "SELECT m.*, u.login AS owner_login, n.name AS node_name, ",
            "g.name AS group_name, ",
            "a.path AS archive_path, a.size_bytes AS archive_bytes, ",
            "a.archived_at AS archived_at, a.snapshots_json AS archive_snapshots ",
            "FROM machines m JOIN users u ON u.id = m.owner_id ",
            "LEFT JOIN nodes n ON n.id = m.node_id ",
            "LEFT JOIN groups g ON g.id = m.group_id ",
            "LEFT JOIN machine_archives a ON a.machine_id = m.id ",
            $tail
        )
    };
}

async fn hydrate_machines(db: &Db, rows: Vec<MachineRow>) -> LabResult<Vec<Machine>> {
    let mut list: Vec<Machine> = rows
        .into_iter()
        .map(Machine::try_from)
        .collect::<LabResult<Vec<_>>>()?;
    if !list.is_empty() {
        let mut pack_map = crate::packs::store::list_all_machine_pack_summaries(db).await?;
        let mut media_map = list_all_machine_media(db).await?;
        let mut share_map = list_all_machine_shares(db).await?;
        for m in &mut list {
            if let Some(packs) = pack_map.remove(&m.id) {
                m.packs = packs;
            }
            if let Some(media) = media_map.remove(&m.id) {
                m.attached_media = media;
            }
            if let Some(shares) = share_map.remove(&m.id) {
                m.shares = shares;
            }
        }
    }
    Ok(list)
}

/// The stored form of a network condition: `NULL` for normal.
fn network_json(c: &lab_core::NetworkCondition) -> Option<Json<&lab_core::NetworkCondition>> {
    (!c.is_normal()).then_some(Json(c))
}

/// The stored form of optional KVM hardware config.
fn hardware_json(h: Option<&MachineHardwareConfig>) -> Option<Json<&MachineHardwareConfig>> {
    h.map(Json)
}

/// The stored form of optional virtual thermal sensor config.
fn thermal_json(t: Option<&lab_core::ThermalConfig>) -> Option<Json<&lab_core::ThermalConfig>> {
    t.filter(|c| c.enabled).map(Json)
}

/// The stored form of optional virtual battery configuration.
fn battery_json(b: Option<&lab_core::BatteryConfig>) -> Option<Json<&lab_core::BatteryConfig>> {
    b.filter(|c| c.enabled).map(Json)
}

/// The stored form of optional physical USB Wi-Fi passthrough attachment.
fn wifi_json(
    w: Option<&lab_core::MachineWifiAttachment>,
) -> Option<Json<&lab_core::MachineWifiAttachment>> {
    w.map(Json)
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
    let visibility = if m.visibility != MachineVisibility::Private {
        m.visibility
    } else if m.shared {
        MachineVisibility::Everyone
    } else {
        MachineVisibility::Private
    };
    let shared = visibility != MachineVisibility::Private;
    let res = sqlx::query(
        "INSERT INTO machines (id, name, owner_id, os, os_variant, provider, node_id, backend_ref, state,
                               vcpus, memory_mib, disk_gib,
                               ip_address, notes, shared, imported, created_at, expires_at,
                               state_changed_at, keep_running,
                               last_activity_at, expires_set_at, network_condition,
                               forked_from_machine_id, forked_from_machine_name, forked_from_snapshot,
                               iso_boot, hardware_json, thermal_config, battery_json, wifi_json, wifi_adapter_id,
                               visibility, group_id, tags)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20,
                 $21, CASE WHEN $18::timestamptz IS NULL THEN NULL ELSE $17 END, $22, $23, $24, $25, $26, $27,
                 $28, $29, $30, $31, $32, $33, $34)",
    )
    .bind(m.id)
    .bind(&m.name)
    .bind(m.owner_id)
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
    .bind(shared)
    .bind(m.imported)
    .bind(m.created_at)
    .bind(m.expires_at)
    .bind(m.state_changed_at)
    .bind(m.keep_running)
    .bind(m.last_activity_at)
    .bind(network_json(&m.network_condition))
    .bind(m.forked_from_machine_id)
    .bind(&m.forked_from_machine_name)
    .bind(&m.forked_from_snapshot)
    .bind(m.iso_boot)
    .bind(hardware_json(m.hardware.as_ref()))
    .bind(thermal_json(m.thermal.as_ref()))
    .bind(battery_json(m.battery.as_ref()))
    .bind(wifi_json(m.wifi.as_ref()))
    .bind(m.wifi.as_ref().map(|w| w.adapter_id.as_str()))
    .bind(enc(&visibility)?)
    .bind(m.group_id)
    .bind(Json(&m.tags))
    .execute(db)
    .await;
    match res {
        Ok(_) => Ok(()),
        Err(e) if is_unique_violation(&e) => {
            if e.as_database_error()
                .and_then(sqlx::error::DatabaseError::constraint)
                == Some("idx_machines_node_wifi_adapter")
            {
                return Err(LabError::conflict(
                    "That USB Wi-Fi adapter is already attached to another machine",
                    Some("Detach it from the other machine or wait and try again."),
                ));
            }
            Err(LabError::invalid(
                format!("There's already a machine called \"{}\"", m.name),
                Some("Pick a different name."),
            ))
        }
        Err(e) => Err(internal(e)),
    }
}

pub async fn get_machine(db: &Db, id: Uuid) -> LabResult<Option<Machine>> {
    Ok(get_machine_with_node(db, id).await?.map(|mw| mw.machine))
}

pub async fn get_machine_with_node(db: &Db, id: Uuid) -> LabResult<Option<MachineWithNode>> {
    let mut mw = sqlx::query_as::<_, MachineRow>(machine_select!("WHERE m.id = $1"))
        .bind(id)
        .fetch_optional(db)
        .await
        .db()?
        .map(MachineWithNode::try_from)
        .transpose()?;
    if let Some(ref mut item) = mw {
        item.machine.packs = crate::packs::store::list_machine_pack_summaries(db, id).await?;
        item.machine.attached_media = list_machine_media(db, id).await?;
        item.machine.shares = list_machine_shares(db, id).await?;
    }
    Ok(mw)
}

pub async fn machine_node_id(db: &Db, id: Uuid) -> LabResult<Option<String>> {
    sqlx::query_scalar("SELECT node_id FROM machines WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
        .db()
}

pub async fn set_machine_node_id(db: &Db, id: Uuid, node_id: &str) -> LabResult<()> {
    sqlx::query("UPDATE machines SET node_id = $2 WHERE id = $1")
        .bind(id)
        .bind(node_id)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn set_machine_setup_incomplete(db: &Db, id: Uuid, incomplete: bool) -> LabResult<()> {
    sqlx::query("UPDATE machines SET setup_incomplete = $2 WHERE id = $1")
        .bind(id)
        .bind(incomplete)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn is_machine_setup_incomplete(db: &Db, id: Uuid) -> LabResult<bool> {
    let val: Option<bool> =
        sqlx::query_scalar("SELECT setup_incomplete FROM machines WHERE id = $1")
            .bind(id)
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
        .bind(id)
        .bind(target_node_id)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn get_machine_restore_target(db: &Db, id: Uuid) -> LabResult<Option<String>> {
    let val: Option<Option<String>> =
        sqlx::query_scalar("SELECT restore_target_node_id FROM machines WHERE id = $1")
            .bind(id)
            .fetch_optional(db)
            .await
            .db()?;
    Ok(val.flatten())
}

pub async fn machine_name_taken(db: &Db, owner: Uuid, name: &str) -> LabResult<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM machines WHERE owner_id = $1 AND LOWER(name) = LOWER($2)",
    )
    .bind(owner)
    .bind(name)
    .fetch_one(db)
    .await
    .db()?;
    Ok(n > 0)
}

pub async fn list_machines(db: &Db) -> LabResult<Vec<Machine>> {
    let rows = sqlx::query_as::<_, MachineRow>(machine_select!("ORDER BY m.created_at"))
        .fetch_all(db)
        .await
        .db()?;
    hydrate_machines(db, rows).await
}

pub async fn list_machines_with_nodes(db: &Db) -> LabResult<Vec<MachineWithNode>> {
    let mut list: Vec<MachineWithNode> =
        sqlx::query_as::<_, MachineRow>(machine_select!("ORDER BY m.created_at"))
            .fetch_all(db)
            .await
            .db()?
            .into_iter()
            .map(MachineWithNode::try_from)
            .collect::<LabResult<Vec<_>>>()?;
    if !list.is_empty() {
        let mut pack_map = crate::packs::store::list_all_machine_pack_summaries(db).await?;
        let mut media_map = list_all_machine_media(db).await?;
        let mut share_map = list_all_machine_shares(db).await?;
        for mw in &mut list {
            if let Some(packs) = pack_map.remove(&mw.machine.id) {
                mw.machine.packs = packs;
            }
            if let Some(media) = media_map.remove(&mw.machine.id) {
                mw.machine.attached_media = media;
            }
            if let Some(shares) = share_map.remove(&mw.machine.id) {
                mw.machine.shares = shares;
            }
        }
    }
    Ok(list)
}

pub async fn list_owned_machines(db: &Db, owner: Uuid) -> LabResult<Vec<Machine>> {
    let rows = sqlx::query_as::<_, MachineRow>(machine_select!(
        "WHERE m.owner_id = $1 ORDER BY m.created_at"
    ))
    .bind(owner)
    .fetch_all(db)
    .await
    .db()?;
    hydrate_machines(db, rows).await
}

/// List all machines currently assigned to `group_id`.
pub async fn list_group_machines(db: &Db, group_id: Uuid) -> LabResult<Vec<Machine>> {
    let rows = sqlx::query_as::<_, MachineRow>(machine_select!(
        "WHERE m.group_id = $1 ORDER BY m.created_at"
    ))
    .bind(group_id)
    .fetch_all(db)
    .await
    .db()?;
    hydrate_machines(db, rows).await
}

pub async fn list_machines_on_node(db: &Db, node_id: &str) -> LabResult<Vec<Machine>> {
    let rows = sqlx::query_as::<_, MachineRow>(machine_select!(
        "WHERE m.node_id = $1 ORDER BY m.created_at"
    ))
    .bind(node_id)
    .fetch_all(db)
    .await
    .db()?;
    hydrate_machines(db, rows).await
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
    .bind(id)
    .bind(enc(state)?)
    .bind(ip)
    .bind(now())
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
    .bind(id)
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
    .bind(id)
    .bind(at)
    .bind(at.map(|_| now()))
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
    let row: Option<(Option<OffsetDateTime>, Option<OffsetDateTime>)> = sqlx::query_as(
        "SELECT COALESCE(expires_set_at, created_at), expiry_warned_at FROM machines WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .db()?;
    Ok(row.unwrap_or_default())
}

/// Record that the owner was warned about upcoming automatic deletion.
pub async fn set_expiry_warned(db: &Db, id: Uuid, at: OffsetDateTime) -> LabResult<()> {
    sqlx::query("UPDATE machines SET expiry_warned_at = $2 WHERE id = $1")
        .bind(id)
        .bind(at)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Record that `labd` is stopping `id` after `hours` of idleness; cleared by
/// [`set_machine_state`] when the machine leaves `stopping`/`stopped`.
pub async fn set_idle_stopped(db: &Db, id: Uuid, hours: Option<u32>) -> LabResult<()> {
    sqlx::query("UPDATE machines SET idle_stopped_hours = $2 WHERE id = $1")
        .bind(id)
        .bind(hours.map(i64::from))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

pub async fn set_keep_running(db: &Db, id: Uuid, on: bool) -> LabResult<()> {
    sqlx::query("UPDATE machines SET keep_running = $2 WHERE id = $1")
        .bind(id)
        .bind(on)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Note activity on a machine (restarts its idle clock). Returns `false` if no row matched.
pub async fn touch_machine(db: &Db, id: Uuid, at: OffsetDateTime) -> LabResult<bool> {
    let res = sqlx::query("UPDATE machines SET last_activity_at = $2 WHERE id = $1")
        .bind(id)
        .bind(at)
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
        .bind(id)
        .bind(network_json(c))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Store a machine's persisted virtual thermal sensor configuration (`None` clears it).
pub async fn set_thermal_config(
    db: &Db,
    id: Uuid,
    cfg: Option<&lab_core::ThermalConfig>,
) -> LabResult<()> {
    sqlx::query("UPDATE machines SET thermal_config = $2 WHERE id = $1")
        .bind(id)
        .bind(thermal_json(cfg))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Store a machine's persisted virtual battery configuration (`None` clears it).
pub async fn set_machine_battery(
    db: &Db,
    id: Uuid,
    cfg: Option<&lab_core::BatteryConfig>,
) -> LabResult<()> {
    sqlx::query("UPDATE machines SET battery_json = $2 WHERE id = $1")
        .bind(id)
        .bind(battery_json(cfg))
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Atomically persist `battery_json` and the `hardware_json.battery` attachment flag in a single
/// row-locked transaction so concurrent thermal/hardware updates cannot be clobbered.
pub async fn set_machine_battery_state(
    db: &Db,
    id: Uuid,
    cfg: Option<&lab_core::BatteryConfig>,
    attached: bool,
) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    let existing_hw: Option<Option<serde_json::Value>> =
        sqlx::query_scalar("SELECT hardware_json FROM machines WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .db()?;
    let mut next_hw: MachineHardwareConfig = existing_hw
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    next_hw.battery = attached.then_some(true);
    let hw_opt = (next_hw != MachineHardwareConfig::default()).then_some(next_hw);
    sqlx::query("UPDATE machines SET battery_json = $2, hardware_json = $3 WHERE id = $1")
        .bind(id)
        .bind(battery_json(cfg))
        .bind(hardware_json(hw_opt.as_ref()))
        .execute(&mut *tx)
        .await
        .db()?;
    tx.commit().await.db()
}

/// Store a machine's persisted physical USB Wi-Fi passthrough lease (`None` clears it).
///
/// Guarded by the `idx_machines_node_wifi_adapter` unique index so two non-archived machines on
/// the same node can never lease the same physical USB port concurrently.
pub async fn set_machine_wifi(
    db: &Db,
    id: Uuid,
    wifi: Option<&lab_core::MachineWifiAttachment>,
) -> LabResult<()> {
    let adapter_id = wifi.map(|w| w.adapter_id.as_str());
    let res = sqlx::query("UPDATE machines SET wifi_json = $2, wifi_adapter_id = $3 WHERE id = $1")
        .bind(id)
        .bind(wifi_json(wifi))
        .bind(adapter_id)
        .execute(db)
        .await;
    match res {
        Ok(_) => Ok(()),
        Err(e) if is_unique_violation(&e) => Err(LabError::conflict(
            "That USB Wi-Fi adapter is already attached to another machine",
            Some("Detach it from the other machine or pick a different free adapter."),
        )),
        Err(e) => Err(internal(e)),
    }
}

/// Update a machine's persisted KVM hardware overrides (`None` clears overrides).
pub async fn set_machine_hardware(
    db: &Db,
    id: Uuid,
    hw: Option<&MachineHardwareConfig>,
) -> LabResult<()> {
    sqlx::query("UPDATE machines SET hardware_json = $2 WHERE id = $1")
        .bind(id)
        .bind(hardware_json(hw))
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
    .bind(id)
    .bind(error)
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected() > 0)
}

pub async fn set_machine_backend_ref(db: &Db, id: Uuid, backend_ref: &str) -> LabResult<()> {
    sqlx::query("UPDATE machines SET backend_ref = $2 WHERE id = $1")
        .bind(id)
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
    let visibility = if shared {
        MachineVisibility::Everyone
    } else {
        MachineVisibility::Private
    };
    let res = sqlx::query(
        "UPDATE machines SET name = $2, notes = $3, shared = $4, visibility = $5 WHERE id = $1",
    )
    .bind(id)
    .bind(name)
    .bind(notes)
    .bind(shared)
    .bind(enc(&visibility)?)
    .execute(db)
    .await;
    match res {
        Ok(_) => Ok(()),
        Err(e) if is_unique_violation(&e) => Err(LabError::invalid(
            format!("There's already a machine called \"{name}\""),
            Some("Pick a different name."),
        )
        .on_field("name")),
        Err(e) => Err(internal(e)),
    }
}

/// Update machine metadata, visibility, group assignment, tags, and optional direct shares atomically.
#[expect(
    clippy::too_many_arguments,
    reason = "atomic machine metadata update passes every persisted column explicitly"
)]
pub async fn update_machine_full(
    db: &Db,
    id: Uuid,
    name: &str,
    notes: &str,
    visibility: MachineVisibility,
    group_id: Option<Uuid>,
    tags: &[String],
    shares: Option<&[MachineShareInput]>,
) -> LabResult<()> {
    let shared = visibility != MachineVisibility::Private;
    let mut tx = db.begin().await.db()?;
    let res = sqlx::query(
        "UPDATE machines
         SET name = $2,
             notes = $3,
             shared = $4,
             visibility = $5,
             group_id = $6,
             tags = $7
         WHERE id = $1",
    )
    .bind(id)
    .bind(name)
    .bind(notes)
    .bind(shared)
    .bind(enc(&visibility)?)
    .bind(group_id)
    .bind(Json(tags))
    .execute(&mut *tx)
    .await;
    match res {
        Ok(_) => {}
        Err(e) if is_unique_violation(&e) => {
            return Err(LabError::invalid(
                format!("There's already a machine called \"{name}\""),
                Some("Pick a different name."),
            )
            .on_field("name"));
        }
        Err(e) => return Err(internal(e)),
    }

    if let Some(entries) = shares {
        sqlx::query("DELETE FROM machine_shares WHERE machine_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .db()?;
        let ts = now();
        for s in entries {
            sqlx::query(
                "INSERT INTO machine_shares (machine_id, user_id, access, created_at)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (machine_id, user_id) DO UPDATE SET access = EXCLUDED.access",
            )
            .bind(id)
            .bind(s.user_id)
            .bind(enc(&s.access)?)
            .bind(ts)
            .execute(&mut *tx)
            .await
            .db()?;
        }
    }

    tx.commit().await.db()
}

/// Transfer machine ownership to `new_owner_id`, optionally updating `group_id` and removing any
/// stale `machine_shares` row for the new owner.
pub async fn transfer_machine_owner(
    db: &Db,
    id: Uuid,
    new_owner_id: Uuid,
    new_group_id: Option<Uuid>,
) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    let res = sqlx::query(
        "UPDATE machines
         SET owner_id = $2,
             group_id = $3
         WHERE id = $1",
    )
    .bind(id)
    .bind(new_owner_id)
    .bind(new_group_id)
    .execute(&mut *tx)
    .await;
    match res {
        Ok(_) => {}
        Err(e) if is_unique_violation(&e) => {
            return Err(LabError::conflict(
                "The target owner already has a machine with that name",
                Some("Rename the machine first, then transfer ownership."),
            )
            .on_field("owner_id"));
        }
        Err(e) => return Err(internal(e)),
    }
    sqlx::query("DELETE FROM machine_shares WHERE machine_id = $1 AND user_id = $2")
        .bind(id)
        .bind(new_owner_id)
        .execute(&mut *tx)
        .await
        .db()?;
    tx.commit().await.db()
}

#[derive(FromRow)]
struct MachineShareRow {
    machine_id: Uuid,
    user_id: Uuid,
    user_login: String,
    user_display_name: String,
    access: String,
}

impl TryFrom<MachineShareRow> for (Uuid, MachineShare) {
    type Error = LabError;

    fn try_from(r: MachineShareRow) -> LabResult<Self> {
        Ok((
            r.machine_id,
            MachineShare {
                user_id: r.user_id,
                user_login: r.user_login,
                user_display_name: r.user_display_name,
                access: dec::<MachineShareAccess>(&r.access)?,
            },
        ))
    }
}

/// List direct collaborator shares for a single machine.
pub async fn list_machine_shares(db: &Db, machine_id: Uuid) -> LabResult<Vec<MachineShare>> {
    let rows: Vec<MachineShareRow> = sqlx::query_as(
        "SELECT s.machine_id, s.user_id, u.login AS user_login,
                u.display_name AS user_display_name, s.access
         FROM machine_shares s
         JOIN users u ON u.id = s.user_id
         WHERE s.machine_id = $1
         ORDER BY LOWER(u.display_name), LOWER(u.login)",
    )
    .bind(machine_id)
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(|r| <(Uuid, MachineShare)>::try_from(r).map(|(_, share)| share))
        .collect()
}

/// Batch-load direct collaborator shares for all machines.
pub async fn list_all_machine_shares(db: &Db) -> LabResult<HashMap<Uuid, Vec<MachineShare>>> {
    let rows: Vec<MachineShareRow> = sqlx::query_as(
        "SELECT s.machine_id, s.user_id, u.login AS user_login,
                u.display_name AS user_display_name, s.access
         FROM machine_shares s
         JOIN users u ON u.id = s.user_id
         ORDER BY LOWER(u.display_name), LOWER(u.login)",
    )
    .fetch_all(db)
    .await
    .db()?;
    let mut map: HashMap<Uuid, Vec<MachineShare>> = HashMap::new();
    for r in rows {
        let (mid, share) = <(Uuid, MachineShare)>::try_from(r)?;
        map.entry(mid).or_default().push(share);
    }
    Ok(map)
}

pub async fn delete_machine(db: &Db, id: Uuid) -> LabResult<()> {
    // Capture the machine's final name and imported flag onto its historical jobs before deletion
    // inside one transaction; `snapshot_meta` cascades automatically via its FK.
    let mut tx = db.begin().await.db()?;
    sqlx::query(
        "UPDATE jobs j
         SET machine_name = m.name, machine_imported = m.imported
         FROM machines m
         WHERE j.machine_id = $1 AND m.id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .db()?;
    sqlx::query("DELETE FROM machines WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .db()?;
    tx.commit().await.db()?;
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
    .bind(id)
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
            .bind(id)
            .fetch_optional(db)
            .await
            .db()?;
    Ok(pending.unwrap_or(false))
}

/// Set or clear the `disk_expand_pending` flag on a machine.
pub async fn set_disk_expand_pending(db: &Db, id: Uuid, pending: bool) -> LabResult<()> {
    sqlx::query("UPDATE machines SET disk_expand_pending = $2 WHERE id = $1")
        .bind(id)
        .bind(pending)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Record the golden/custom base image ID a machine was linked-cloned from (used for `used_by`
/// tracking even on raw base images that have no `machine_guest` credentials row).
pub async fn set_machine_base_image_id(
    db: &Db,
    id: Uuid,
    base_image_id: Option<Uuid>,
) -> LabResult<()> {
    sqlx::query("UPDATE machines SET base_image_id = $2 WHERE id = $1")
        .bind(id)
        .bind(base_image_id)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Look up the base image ID recorded on a machine (`machines.base_image_id`).
pub async fn get_machine_base_image_id(db: &Db, id: Uuid) -> LabResult<Option<Uuid>> {
    let val: Option<Option<Uuid>> =
        sqlx::query_scalar("SELECT base_image_id FROM machines WHERE id = $1")
            .bind(id)
            .fetch_optional(db)
            .await
            .db()?;
    Ok(val.flatten())
}

// ---------- machine_media (attached optical ISOs) ----------

#[derive(FromRow)]
struct MachineMediaRow {
    machine_id: Uuid,
    target_dev: String,
    image_id: Uuid,
    image_name: String,
    boot_order: Option<i32>,
}

impl From<MachineMediaRow> for AttachedMedia {
    fn from(r: MachineMediaRow) -> Self {
        Self {
            target_dev: r.target_dev,
            image_id: Some(r.image_id),
            image_name: Some(r.image_name),
            boot_order: r.boot_order.and_then(|o| u32::try_from(o).ok()),
        }
    }
}

/// List library ISO(s) currently mounted in `machine_id`'s optical drives, ordered by `target_dev`.
pub async fn list_machine_media(db: &Db, machine_id: Uuid) -> LabResult<Vec<AttachedMedia>> {
    let rows: Vec<MachineMediaRow> = sqlx::query_as(
        "SELECT mm.machine_id, mm.target_dev, mm.image_id, i.name AS image_name, mm.boot_order
         FROM machine_media mm
         JOIN images i ON i.id = mm.image_id
         WHERE mm.machine_id = $1
         ORDER BY mm.target_dev",
    )
    .bind(machine_id)
    .fetch_all(db)
    .await
    .db()?;
    Ok(rows.into_iter().map(AttachedMedia::from).collect())
}

/// Batch-load mounted library ISOs for all machines, keyed by `machine_id`.
pub async fn list_all_machine_media(db: &Db) -> LabResult<HashMap<Uuid, Vec<AttachedMedia>>> {
    let rows: Vec<MachineMediaRow> = sqlx::query_as(
        "SELECT mm.machine_id, mm.target_dev, mm.image_id, i.name AS image_name, mm.boot_order
         FROM machine_media mm
         JOIN images i ON i.id = mm.image_id
         ORDER BY mm.machine_id, mm.target_dev",
    )
    .fetch_all(db)
    .await
    .db()?;
    let mut map: HashMap<Uuid, Vec<AttachedMedia>> = HashMap::new();
    for row in rows {
        let mid = row.machine_id;
        map.entry(mid).or_default().push(AttachedMedia::from(row));
    }
    Ok(map)
}

/// Insert or replace the mounted library ISO for `(machine_id, target_dev)`.
pub async fn upsert_machine_media(
    db: &Db,
    machine_id: Uuid,
    target_dev: &str,
    image_id: Uuid,
    boot_order: Option<u32>,
) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO machine_media (machine_id, target_dev, image_id, boot_order, attached_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (machine_id, target_dev) DO UPDATE
         SET image_id = EXCLUDED.image_id,
             boot_order = COALESCE(EXCLUDED.boot_order, machine_media.boot_order),
             attached_at = EXCLUDED.attached_at",
    )
    .bind(machine_id)
    .bind(target_dev)
    .bind(image_id)
    .bind(boot_order.and_then(|o| i32::try_from(o).ok()))
    .bind(now())
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Remove a single mounted optical media slot from `machine_media`.
pub async fn delete_machine_media_slot(
    db: &Db,
    machine_id: Uuid,
    target_dev: &str,
) -> LabResult<()> {
    sqlx::query("DELETE FROM machine_media WHERE machine_id = $1 AND target_dev = $2")
        .bind(machine_id)
        .bind(target_dev)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Remove all mounted optical media rows for `machine_id` (e.g. when archiving).
pub async fn clear_machine_media(db: &Db, machine_id: Uuid) -> LabResult<()> {
    sqlx::query("DELETE FROM machine_media WHERE machine_id = $1")
        .bind(machine_id)
        .execute(db)
        .await
        .db()?;
    Ok(())
}
