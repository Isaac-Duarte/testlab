//! Compute node (`nodes`), one-time onboarding token (`node_join_tokens`), and active build VM
//! (`active_build_vms`) persistence.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::Key;
use chacha20poly1305::aead::Generate as _;
use lab_core::{ApiError, LabError, LabResult, NodeCapabilities, NodeUpdateOverride, ProviderKind};
use sqlx::FromRow;
use sqlx::types::Json;
use subtle::ConstantTimeEq as _;
use time::OffsetDateTime;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{Db, DbExt, dec, enc, hash_token, is_unique_violation, now};
use crate::error::internal;

/// Default node id seeded for a co-located/local provider during Phase 1.
pub const LOCAL_NODE_ID: &str = "local";

/// Prefix for one-time worker enrollment tokens (`labjoin_<8hex>_<32B>`).
pub const JOIN_TOKEN_PREFIX: &str = "labjoin_";

/// Reserved path segments under `/api/nodes/*` that no enrolled node slug may shadow.
pub const RESERVED_NODE_SLUGS: &[&str] = &["join-tokens", "update-policy", "updates", "releases"];

/// Persisted compute node record (`nodes` table).
#[derive(Debug, Clone, PartialEq)]
pub struct NodeRecord {
    pub id: String,
    pub name: String,
    pub provider: ProviderKind,
    pub arch: String,
    pub target_triple: String,
    pub token_prefix: String,
    pub token_hash: String,
    pub draining: bool,
    pub schedulable: bool,
    pub memory_reserve_mib: u64,
    pub max_vms: Option<u32>,
    pub labels: Vec<String>,
    pub capabilities: NodeCapabilities,
    pub version: Option<String>,
    pub update_policy: NodeUpdateOverride,
    pub update_hold_reason: Option<String>,
    pub last_update_at: Option<OffsetDateTime>,
    pub last_update_error: Option<ApiError>,
    pub last_seen_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
}

#[derive(FromRow)]
struct NodeRow {
    id: String,
    name: String,
    provider: String,
    arch: String,
    target_triple: String,
    token_prefix: String,
    token_hash: String,
    draining: bool,
    schedulable: bool,
    memory_reserve_mib: i64,
    max_vms: Option<i32>,
    labels_json: Json<Vec<String>>,
    capabilities_json: Json<NodeCapabilities>,
    version: Option<String>,
    update_policy: String,
    update_hold_reason: Option<String>,
    last_update_at: Option<OffsetDateTime>,
    last_update_error_json: Option<Json<ApiError>>,
    last_seen_at: Option<OffsetDateTime>,
    created_at: OffsetDateTime,
}

impl TryFrom<NodeRow> for NodeRecord {
    type Error = LabError;

    fn try_from(r: NodeRow) -> LabResult<Self> {
        Ok(Self {
            id: r.id,
            name: r.name,
            provider: dec(&r.provider)?,
            arch: r.arch,
            target_triple: r.target_triple,
            token_prefix: r.token_prefix,
            token_hash: r.token_hash,
            draining: r.draining,
            schedulable: r.schedulable,
            memory_reserve_mib: r.memory_reserve_mib.max(0) as u64,
            max_vms: r.max_vms.map(|v| v.max(0) as u32),
            labels: r.labels_json.0,
            capabilities: r.capabilities_json.0,
            version: r.version,
            update_policy: r
                .update_policy
                .parse()
                .map_err(|e: String| LabError::Other(e.into()))?,
            update_hold_reason: r.update_hold_reason,
            last_update_at: r.last_update_at,
            last_update_error: r.last_update_error_json.map(|e| e.0),
            last_seen_at: r.last_seen_at,
            created_at: r.created_at,
        })
    }
}

/// Persisted one-time worker enrollment token (`node_join_tokens` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeJoinTokenRecord {
    pub id: Uuid,
    pub token_prefix: String,
    pub token_hash: String,
    pub suggested_name: Option<String>,
    pub expected_provider: Option<ProviderKind>,
    pub created_by: Uuid,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub used_at: Option<OffsetDateTime>,
    pub used_by_node_id: Option<String>,
}

#[derive(FromRow)]
struct JoinTokenRow {
    id: Uuid,
    token_prefix: String,
    token_hash: String,
    suggested_name: Option<String>,
    expected_provider: Option<String>,
    created_by: Uuid,
    created_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    used_at: Option<OffsetDateTime>,
    used_by_node_id: Option<String>,
}

impl TryFrom<JoinTokenRow> for NodeJoinTokenRecord {
    type Error = LabError;

    fn try_from(r: JoinTokenRow) -> LabResult<Self> {
        Ok(Self {
            id: r.id,
            token_prefix: r.token_prefix,
            token_hash: r.token_hash,
            suggested_name: r.suggested_name,
            expected_provider: r.expected_provider.as_deref().map(dec).transpose()?,
            created_by: r.created_by,
            created_at: r.created_at,
            expires_at: r.expires_at,
            used_at: r.used_at,
            used_by_node_id: r.used_by_node_id,
        })
    }
}

/// Extract the `labnode_<8hex>` or `labjoin_<8hex>` lookup prefix from a raw bearer token.
#[must_use]
pub fn extract_token_prefix(raw: &str, expected_kind_prefix: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix(expected_kind_prefix)?;
    let (hex_part, body) = rest.split_once('_')?;
    if hex_part.len() != 8 || !hex_part.chars().all(|c| c.is_ascii_hexdigit()) || body.is_empty() {
        return None;
    }
    Some(format!(
        "{expected_kind_prefix}{}",
        hex_part.to_ascii_lowercase()
    ))
}

/// Generate a fresh 256-bit join token `(token_prefix, plaintext_secret, sha256_hex)`.
#[must_use]
pub fn generate_join_token() -> (String, String, String) {
    let prefix_bytes = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
    let secret_bytes = Zeroizing::new(<[u8; 32]>::from(Key::generate()));
    let prefix = format!("{JOIN_TOKEN_PREFIX}{}", hex::encode(&prefix_bytes[..4]));
    let body = URL_SAFE_NO_PAD.encode(*secret_bytes);
    let full = format!("{prefix}_{body}");
    let hash = hash_token(&full);
    (prefix, full, hash)
}

/// Insert a new compute node row.
pub async fn insert_node(db: &Db, n: &NodeRecord) -> LabResult<()> {
    let res = sqlx::query(
        "INSERT INTO nodes (id, name, provider, arch, target_triple, token_prefix, token_hash, draining,
                            schedulable, memory_reserve_mib, max_vms, labels_json,
                            capabilities_json, version, update_policy, update_hold_reason,
                            last_update_at, last_update_error_json, last_seen_at, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20)",
    )
    .bind(&n.id)
    .bind(&n.name)
    .bind(enc(&n.provider)?)
    .bind(&n.arch)
    .bind(&n.target_triple)
    .bind(&n.token_prefix)
    .bind(&n.token_hash)
    .bind(n.draining)
    .bind(n.schedulable)
    .bind(n.memory_reserve_mib as i64)
    .bind(n.max_vms.map(|v| v as i32))
    .bind(Json(&n.labels))
    .bind(Json(&n.capabilities))
    .bind(&n.version)
    .bind(n.update_policy.as_str())
    .bind(&n.update_hold_reason)
    .bind(n.last_update_at)
    .bind(n.last_update_error.as_ref().map(Json))
    .bind(n.last_seen_at)
    .bind(n.created_at)
    .execute(db)
    .await;
    match res {
        Ok(_) => Ok(()),
        Err(e) if is_unique_violation(&e) => Err(LabError::conflict(
            format!("A compute node with id \"{}\" already exists", n.id),
            Some("Pick a different node id or remove the existing node first."),
        )),
        Err(e) => Err(internal(e)),
    }
}

/// Ensure the Phase 1 local node row (`id = "local"`) exists in PostgreSQL so `machines.node_id`
/// foreign-key constraints are always satisfied for in-process `LibvirtProvider` / `FakeProvider`.
pub async fn ensure_local_node(
    db: &Db,
    provider: ProviderKind,
    memory_reserve_mib: u64,
) -> LabResult<NodeRecord> {
    let ts = now();
    let arch = std::env::consts::ARCH;
    let caps = NodeCapabilities {
        live_snapshots: true,
        hibernate: true,
        send_key: true,
        send_mouse: true,
        net_offline: true,
        net_isolated: true,
        net_slow_tc: true,
        flatten_disk: true,
        archive_export: true,
        domain_stats: true,
        cdrom_media: provider == ProviderKind::Libvirt,
        remote_update: false,
        thermal_sensors: provider == ProviderKind::Libvirt,
        battery_emulation: provider == ProviderKind::Libvirt,
        wifi_passthrough: provider == ProviderKind::Libvirt,
    };
    sqlx::query(
        "INSERT INTO nodes (id, name, provider, arch, token_prefix, token_hash, draining,
                            schedulable, memory_reserve_mib, max_vms, labels_json,
                            capabilities_json, version, last_seen_at, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, FALSE, TRUE, $7, NULL, '[]'::jsonb, $8, $9, $10, $10)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(LOCAL_NODE_ID)
    .bind("Local host")
    .bind(enc(&provider)?)
    .bind(arch)
    // Non-`labnode_` prefix ensures no remote WebSocket client can authenticate as the local node.
    .bind(format!("local_builtin_{LOCAL_NODE_ID}"))
    .bind("0".repeat(64))
    .bind(memory_reserve_mib as i64)
    .bind(Json(&caps))
    .bind(env!("CARGO_PKG_VERSION"))
    .bind(ts)
    .execute(db)
    .await
    .db()?;
    get_node(db, LOCAL_NODE_ID)
        .await?
        .ok_or_else(|| LabError::Other("local node row vanished after insert".into()))
}

/// Seed or update a DB `nodes` row for a statically configured `[tart]` node so `machines.node_id`
/// foreign keys and DB-backed `/api/node/ws` lookup stay consistent.
pub async fn ensure_static_node(
    db: &Db,
    id: &str,
    name: &str,
    provider: ProviderKind,
    token_hash: &str,
    max_vms: Option<u32>,
    memory_reserve_mib: u64,
) -> LabResult<NodeRecord> {
    let ts = now();
    let prefix = format!("static_{id}");
    sqlx::query(
        "INSERT INTO nodes (id, name, provider, arch, token_prefix, token_hash, draining,
                            schedulable, memory_reserve_mib, max_vms, labels_json,
                            capabilities_json, version, last_seen_at, created_at)
         VALUES ($1, $2, $3, '', $4, $5, FALSE, TRUE, $6, $7, '[]'::jsonb, '{}'::jsonb, NULL, NULL, $8)
         ON CONFLICT (id) DO UPDATE SET
             name = EXCLUDED.name,
             provider = EXCLUDED.provider,
             token_hash = EXCLUDED.token_hash,
             memory_reserve_mib = EXCLUDED.memory_reserve_mib,
             max_vms = EXCLUDED.max_vms",
    )
    .bind(id)
    .bind(name)
    .bind(enc(&provider)?)
    .bind(&prefix)
    .bind(token_hash)
    .bind(memory_reserve_mib as i64)
    .bind(max_vms.map(|v| v as i32))
    .bind(ts)
    .execute(db)
    .await
    .db()?;
    get_node(db, id)
        .await?
        .ok_or_else(|| LabError::Other("static node row vanished after upsert".into()))
}

pub async fn get_node(db: &Db, id: &str) -> LabResult<Option<NodeRecord>> {
    sqlx::query_as::<_, NodeRow>("SELECT * FROM nodes WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
        .db()?
        .map(NodeRecord::try_from)
        .transpose()
}

pub async fn find_node_by_token_prefix(
    db: &Db,
    token_prefix: &str,
) -> LabResult<Option<NodeRecord>> {
    sqlx::query_as::<_, NodeRow>("SELECT * FROM nodes WHERE token_prefix = $1")
        .bind(token_prefix)
        .fetch_optional(db)
        .await
        .db()?
        .map(NodeRecord::try_from)
        .transpose()
}

pub async fn list_nodes(db: &Db) -> LabResult<Vec<NodeRecord>> {
    sqlx::query_as::<_, NodeRow>("SELECT * FROM nodes ORDER BY created_at, id")
        .fetch_all(db)
        .await
        .db()?
        .into_iter()
        .map(NodeRecord::try_from)
        .collect()
}

/// Update runtime metadata observed in `Hello` / connect / disconnect events.
#[expect(
    clippy::too_many_arguments,
    reason = "direct column update for node runtime handshake metadata"
)]
pub async fn update_node_runtime(
    db: &Db,
    id: &str,
    name: Option<&str>,
    arch: &str,
    target_triple: Option<&str>,
    version: Option<&str>,
    capabilities: &NodeCapabilities,
    last_seen_at: OffsetDateTime,
) -> LabResult<()> {
    let triple = target_triple.map_or("", str::trim);
    sqlx::query(
        "UPDATE nodes
         SET name = COALESCE($2, name),
             arch = CASE WHEN $3 = '' THEN arch ELSE $3 END,
             target_triple = CASE WHEN $4 = '' THEN target_triple ELSE $4 END,
             version = COALESCE($5, version),
             capabilities_json = $6,
             last_seen_at = $7
         WHERE id = $1",
    )
    .bind(id)
    .bind(name.filter(|s| !s.trim().is_empty()))
    .bind(arch)
    .bind(triple)
    .bind(version)
    .bind(Json(capabilities))
    .bind(last_seen_at)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Persist the last update completion timestamp and/or error on a node row.
pub async fn record_node_update_outcome(
    db: &Db,
    id: &str,
    last_update_at: Option<OffsetDateTime>,
    last_update_error: Option<&ApiError>,
    clear_error: bool,
) -> LabResult<Option<NodeRecord>> {
    sqlx::query(
        "UPDATE nodes
         SET last_update_at = COALESCE($2, last_update_at),
             last_update_error_json = CASE WHEN $3 THEN $4 ELSE last_update_error_json END
         WHERE id = $1",
    )
    .bind(id)
    .bind(last_update_at)
    .bind(clear_error || last_update_error.is_some())
    .bind(last_update_error.map(Json))
    .execute(db)
    .await
    .db()?;
    get_node(db, id).await
}

/// Set or clear a node's `draining` flag in PostgreSQL and return the updated row.
pub async fn set_node_draining(db: &Db, id: &str, draining: bool) -> LabResult<Option<NodeRecord>> {
    sqlx::query("UPDATE nodes SET draining = $2 WHERE id = $1")
        .bind(id)
        .bind(draining)
        .execute(db)
        .await
        .db()?;
    get_node(db, id).await
}

/// Update `last_seen_at` on connect, disconnect, or debounced intervals.
pub async fn touch_node_last_seen(db: &Db, id: &str, at: OffsetDateTime) -> LabResult<()> {
    sqlx::query("UPDATE nodes SET last_seen_at = $2 WHERE id = $1")
        .bind(id)
        .bind(at)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// Update administrative settings for a node (name, draining, schedulable, limits, labels,
/// update policy, and hold reason).
#[expect(
    clippy::too_many_arguments,
    reason = "direct column update for node settings"
)]
pub async fn update_node_settings(
    db: &Db,
    id: &str,
    name: Option<&str>,
    draining: Option<bool>,
    schedulable: Option<bool>,
    memory_reserve_mib: Option<u64>,
    max_vms: Option<Option<u32>>,
    labels: Option<&[String]>,
    update_policy: Option<NodeUpdateOverride>,
    update_hold_reason: Option<Option<&str>>,
) -> LabResult<Option<NodeRecord>> {
    sqlx::query(
        "UPDATE nodes
         SET name = COALESCE($2, name),
             draining = COALESCE($3, draining),
             schedulable = COALESCE($4, schedulable),
             memory_reserve_mib = COALESCE($5, memory_reserve_mib),
             max_vms = CASE WHEN $6 THEN $7 ELSE max_vms END,
             labels_json = COALESCE($8, labels_json),
             update_policy = COALESCE($9, update_policy),
             update_hold_reason = CASE WHEN $10 THEN $11 ELSE update_hold_reason END
         WHERE id = $1",
    )
    .bind(id)
    .bind(name)
    .bind(draining)
    .bind(schedulable)
    .bind(memory_reserve_mib.map(|m| m as i64))
    .bind(max_vms.is_some())
    .bind(max_vms.flatten().map(|v| v as i32))
    .bind(labels.map(Json))
    .bind(update_policy.map(NodeUpdateOverride::as_str))
    .bind(update_hold_reason.is_some())
    .bind(update_hold_reason.flatten())
    .execute(db)
    .await
    .db()?;
    get_node(db, id).await
}

/// Rotate or invalidate a node's token hash/prefix so its previous credential can no longer connect.
pub async fn replace_node_token(
    db: &Db,
    id: &str,
    token_prefix: &str,
    token_hash: &str,
) -> LabResult<bool> {
    let res = sqlx::query("UPDATE nodes SET token_prefix = $2, token_hash = $3 WHERE id = $1")
        .bind(id)
        .bind(token_prefix)
        .bind(token_hash)
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected() > 0)
}

/// Delete a node row (fails with `409 Conflict` if machines still reference it unless `force` is true).
pub async fn delete_node(db: &Db, id: &str) -> LabResult<bool> {
    delete_node_with_force(db, id, false).await
}

/// Delete a node row, optionally force-deleting machine rows still referencing it first.
pub async fn delete_node_with_force(db: &Db, id: &str, force: bool) -> LabResult<bool> {
    let mut tx = db.begin().await.db()?;
    if force {
        sqlx::query("DELETE FROM machines WHERE node_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .db()?;
    }
    let res = sqlx::query("DELETE FROM nodes WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await;
    match res {
        Ok(r) => {
            tx.commit().await.db()?;
            Ok(r.rows_affected() > 0)
        }
        Err(sqlx::Error::Database(d)) if d.is_foreign_key_violation() => Err(LabError::conflict(
            format!("Node \"{id}\" still has machines assigned to it"),
            Some(
                "Delete or archive the node's machines first, or pass ?force=true to force removal.",
            ),
        )),
        Err(e) => Err(internal(e)),
    }
}

/// List all join tokens together with their creator's login email, newest first.
pub async fn list_join_tokens_with_creator(
    db: &Db,
) -> LabResult<Vec<(NodeJoinTokenRecord, Option<String>)>> {
    #[derive(FromRow)]
    struct JoinTokenWithCreatorRow {
        id: Uuid,
        token_prefix: String,
        token_hash: String,
        suggested_name: Option<String>,
        expected_provider: Option<String>,
        created_by: Uuid,
        created_by_login: Option<String>,
        created_at: OffsetDateTime,
        expires_at: OffsetDateTime,
        used_at: Option<OffsetDateTime>,
        used_by_node_id: Option<String>,
    }
    let rows = sqlx::query_as::<_, JoinTokenWithCreatorRow>(
        "SELECT t.*, u.login AS created_by_login
         FROM node_join_tokens t
         LEFT JOIN users u ON u.id = t.created_by
         ORDER BY t.created_at DESC",
    )
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(|r| {
            let login = r.created_by_login;
            let rec = NodeJoinTokenRecord::try_from(JoinTokenRow {
                id: r.id,
                token_prefix: r.token_prefix,
                token_hash: r.token_hash,
                suggested_name: r.suggested_name,
                expected_provider: r.expected_provider,
                created_by: r.created_by,
                created_at: r.created_at,
                expires_at: r.expires_at,
                used_at: r.used_at,
                used_by_node_id: r.used_by_node_id,
            })?;
            Ok((rec, login))
        })
        .collect()
}

// ---------- node_join_tokens ----------

/// Mint a short-lived one-time join token (default 15m TTL).
pub async fn create_join_token(
    db: &Db,
    created_by: Uuid,
    suggested_name: Option<&str>,
    expected_provider: Option<ProviderKind>,
    ttl_secs: i64,
) -> LabResult<(NodeJoinTokenRecord, String)> {
    let id = Uuid::new_v4();
    let created = now();
    let expires = created + time::Duration::seconds(ttl_secs.max(60));
    let (prefix, secret, hash) = generate_join_token();
    let provider_str = expected_provider.as_ref().map(enc).transpose()?;

    sqlx::query(
        "INSERT INTO node_join_tokens
             (id, token_prefix, token_hash, suggested_name, expected_provider,
              created_by, created_at, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(&prefix)
    .bind(&hash)
    .bind(suggested_name)
    .bind(&provider_str)
    .bind(created_by)
    .bind(created)
    .bind(expires)
    .execute(db)
    .await
    .db()?;

    let rec = NodeJoinTokenRecord {
        id,
        token_prefix: prefix,
        token_hash: hash,
        suggested_name: suggested_name.map(str::to_owned),
        expected_provider,
        created_by,
        created_at: created,
        expires_at: expires,
        used_at: None,
        used_by_node_id: None,
    };
    Ok((rec, secret))
}

/// List all join tokens, newest first.
pub async fn list_join_tokens(db: &Db) -> LabResult<Vec<NodeJoinTokenRecord>> {
    sqlx::query_as::<_, JoinTokenRow>("SELECT * FROM node_join_tokens ORDER BY created_at DESC")
        .fetch_all(db)
        .await
        .db()?
        .into_iter()
        .map(NodeJoinTokenRecord::try_from)
        .collect()
}

/// Delete an unused join token by id.
pub async fn delete_join_token(db: &Db, id: Uuid) -> LabResult<bool> {
    let res = sqlx::query("DELETE FROM node_join_tokens WHERE id = $1 AND used_at IS NULL")
        .bind(id)
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected() > 0)
}

/// Verify that `raw_join_token` matches an active, unused, unexpired join token WITHOUT consuming
/// it (used by `/api/node/releases/*` so fresh workers can download signed binaries from the
/// controller before running `lab-node join`).
pub async fn verify_unused_join_token(db: &Db, raw_join_token: &str) -> LabResult<bool> {
    let trimmed = raw_join_token.trim();
    let Some(prefix) = extract_token_prefix(trimmed, JOIN_TOKEN_PREFIX) else {
        return Ok(false);
    };
    let candidate_hash = hash_token(trimmed);
    let now_ts = now();

    let row: Option<JoinTokenRow> = sqlx::query_as(
        "SELECT * FROM node_join_tokens
         WHERE token_prefix = $1
           AND used_at IS NULL
           AND expires_at > $2",
    )
    .bind(&prefix)
    .bind(now_ts)
    .fetch_optional(db)
    .await
    .db()?;

    let Some(row) = row else {
        return Ok(false);
    };
    let token = NodeJoinTokenRecord::try_from(row)?;
    let matches = token.token_hash.len() == candidate_hash.len()
        && bool::from(token.token_hash.as_bytes().ct_eq(candidate_hash.as_bytes()));
    Ok(matches)
}

/// Parameters supplied by a worker during `POST /api/node/join`.
pub struct JoinEnrollParams<'a> {
    pub raw_join_token: &'a str,
    pub requested_name: Option<&'a str>,
    pub hostname: &'a str,
    pub provider: ProviderKind,
    pub arch: &'a str,
    pub node_version: &'a str,
    pub capabilities: &'a NodeCapabilities,
    pub memory_reserve_mib: u64,
    pub max_vms: Option<u32>,
    pub labels: &'a [String],
}

/// Derive a clean node slug (`[a-z0-9-]`, max 48 chars) from a display name or hostname.
#[must_use]
pub fn slugify_node_id(raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 48 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "node".to_owned()
    } else if RESERVED_NODE_SLUGS.contains(&trimmed.as_str()) {
        format!("{trimmed}-node")
    } else {
        trimmed
    }
}

/// Atomically claim a one-time `labjoin_...` token, insert the enrolled `nodes` row with a fresh
/// persistent `labnode_...` credential, and record `used_by_node_id` in FK-safe order (§7.3).
pub async fn enroll_node_with_join_token(
    db: &Db,
    p: &JoinEnrollParams<'_>,
) -> LabResult<(NodeRecord, String)> {
    enroll_node_inner(db, p, None).await
}

/// Convenience wrapper for tests calling `claim_join_token_and_register_node` directly with explicit `node_id`.
#[expect(
    clippy::too_many_arguments,
    reason = "atomic enrollment transaction parameters"
)]
pub async fn claim_join_token_and_register_node(
    db: &Db,
    raw_join_token: &str,
    node_id: &str,
    node_name: &str,
    provider: ProviderKind,
    arch: &str,
    memory_reserve_mib: u64,
    max_vms: Option<u32>,
) -> LabResult<(NodeRecord, String)> {
    let caps = NodeCapabilities::default();
    let params = JoinEnrollParams {
        raw_join_token,
        requested_name: Some(node_name),
        hostname: "",
        provider,
        arch,
        node_version: "",
        capabilities: &caps,
        memory_reserve_mib,
        max_vms,
        labels: &[],
    };
    enroll_node_inner(db, &params, Some(node_id)).await
}

async fn enroll_node_inner(
    db: &Db,
    p: &JoinEnrollParams<'_>,
    explicit_node_id: Option<&str>,
) -> LabResult<(NodeRecord, String)> {
    let Some(prefix) = extract_token_prefix(p.raw_join_token, JOIN_TOKEN_PREFIX) else {
        return Err(LabError::unauthenticated("Invalid join token format"));
    };
    let candidate_hash = hash_token(p.raw_join_token.trim());
    let now_ts = now();

    let mut tx = db.begin().await.db()?;

    // Step 1: Atomically claim the token row inside the transaction.
    let claimed: Option<JoinTokenRow> = sqlx::query_as(
        "UPDATE node_join_tokens
         SET used_at = $2
         WHERE token_prefix = $1
           AND used_at IS NULL
           AND expires_at > $2
         RETURNING *",
    )
    .bind(&prefix)
    .bind(now_ts)
    .fetch_optional(&mut *tx)
    .await
    .db()?;

    let Some(token_row) = claimed else {
        return Err(LabError::unauthenticated(
            "Join token is invalid, expired, or has already been used",
        ));
    };
    let token = NodeJoinTokenRecord::try_from(token_row)?;

    // Step 2: Constant-time SHA-256 verification (rollback on mismatch).
    let hash_matches = token.token_hash.len() == candidate_hash.len()
        && bool::from(token.token_hash.as_bytes().ct_eq(candidate_hash.as_bytes()));
    if !hash_matches {
        return Err(LabError::unauthenticated("Join token verification failed"));
    }

    // Step 3: Enforce optional provider pin.
    if let Some(expected) = token.expected_provider
        && expected != p.provider
    {
        return Err(LabError::invalid(
            format!(
                "This join token is pinned to provider {expected:?}, not {:?}",
                p.provider
            ),
            Some("Mint a join token matching this worker's hypervisor provider."),
        ));
    }

    // Step 4: Resolve effective node display name and unique node slug id.
    let effective_name = p
        .requested_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            token
                .suggested_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            let h = p.hostname.trim();
            (!h.is_empty()).then_some(h)
        })
        .or(explicit_node_id)
        .unwrap_or("worker-node")
        .to_owned();

    let node_id = if let Some(explicit) = explicit_node_id {
        let trimmed = explicit.trim();
        if RESERVED_NODE_SLUGS.contains(&trimmed) {
            return Err(LabError::invalid(
                format!("Node id \"{trimmed}\" is reserved"),
                Some("Pick a different node id."),
            ));
        }
        trimmed.to_owned()
    } else {
        let base_slug = slugify_node_id(&effective_name);
        let mut candidate = base_slug.clone();
        for suffix in 2u32..=100 {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM nodes WHERE id = $1)")
                    .bind(&candidate)
                    .fetch_one(&mut *tx)
                    .await
                    .db()?;
            if !exists {
                break;
            }
            candidate = format!("{base_slug}-{suffix}");
        }
        candidate
    };

    // Step 5: Mint persistent node credential and INSERT into `nodes` BEFORE updating FK column.
    let (node_secret, node_hash) = crate::api::nodes::generate_node_token();
    let node_prefix = extract_token_prefix(&node_secret, crate::api::nodes::NODE_TOKEN_PREFIX)
        .ok_or_else(|| LabError::Other("generated node token missing prefix".into()))?;
    let version = (!p.node_version.trim().is_empty()).then(|| p.node_version.trim().to_owned());

    let insert_res = sqlx::query(
        "INSERT INTO nodes (id, name, provider, arch, token_prefix, token_hash, draining,
                            schedulable, memory_reserve_mib, max_vms, labels_json,
                            capabilities_json, version, last_seen_at, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, FALSE, TRUE, $7, $8, $9, $10, $11, NULL, $12)",
    )
    .bind(&node_id)
    .bind(&effective_name)
    .bind(enc(&p.provider)?)
    .bind(p.arch)
    .bind(&node_prefix)
    .bind(&node_hash)
    .bind(p.memory_reserve_mib as i64)
    .bind(p.max_vms.map(|v| v as i32))
    .bind(Json(p.labels))
    .bind(Json(p.capabilities))
    .bind(&version)
    .bind(now_ts)
    .execute(&mut *tx)
    .await;

    if let Err(e) = insert_res {
        if is_unique_violation(&e) {
            let hint = if explicit_node_id.is_some() {
                "Pass a different --node-id or remove the existing node first."
            } else {
                "Pass a different --name or remove the existing node first."
            };
            return Err(LabError::conflict(
                format!("Node id \"{node_id}\" is already registered"),
                Some(hint),
            ));
        }
        return Err(internal(e));
    }

    // Step 6: Link `used_by_node_id` now that `nodes(id)` exists (FK-safe order).
    sqlx::query("UPDATE node_join_tokens SET used_by_node_id = $2 WHERE id = $1")
        .bind(token.id)
        .bind(&node_id)
        .execute(&mut *tx)
        .await
        .db()?;

    tx.commit().await.db()?;

    let node = NodeRecord {
        id: node_id,
        name: effective_name,
        provider: p.provider,
        arch: p.arch.to_owned(),
        target_triple: String::new(),
        token_prefix: node_prefix,
        token_hash: node_hash,
        draining: false,
        schedulable: true,
        memory_reserve_mib: p.memory_reserve_mib,
        max_vms: p.max_vms,
        labels: p.labels.to_vec(),
        capabilities: p.capabilities.clone(),
        version,
        update_policy: NodeUpdateOverride::Inherit,
        update_hold_reason: None,
        last_update_at: None,
        last_update_error: None,
        last_seen_at: None,
        created_at: now_ts,
    };
    Ok((node, node_secret))
}

// ---------- active_build_vms (§3.2 BuildGolden / CloudBuild tracking) ----------

/// Record an active golden/cloud build VM on `node_id` so orphans are reaped on node reconnect.
pub async fn register_active_build_vm(
    db: &Db,
    node_id: &str,
    vm_name: &str,
    job_id: Option<Uuid>,
) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO active_build_vms (node_id, vm_name, job_id, created_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (node_id, vm_name) DO UPDATE SET
             job_id = EXCLUDED.job_id,
             created_at = EXCLUDED.created_at",
    )
    .bind(node_id)
    .bind(vm_name)
    .bind(job_id)
    .bind(now())
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Remove an active build VM record once the build finishes or the orphan is reaped.
pub async fn clear_active_build_vm(db: &Db, node_id: &str, vm_name: &str) -> LabResult<()> {
    sqlx::query("DELETE FROM active_build_vms WHERE node_id = $1 AND vm_name = $2")
        .bind(node_id)
        .bind(vm_name)
        .execute(db)
        .await
        .db()?;
    Ok(())
}

/// List tracked build VMs for a node (`(vm_name, job_id)`).
pub async fn list_active_build_vms(
    db: &Db,
    node_id: &str,
) -> LabResult<Vec<(String, Option<Uuid>)>> {
    sqlx::query_as(
        "SELECT vm_name, job_id FROM active_build_vms WHERE node_id = $1 ORDER BY created_at",
    )
    .bind(node_id)
    .fetch_all(db)
    .await
    .db()
}

/// Look up the active golden/cloud build VM `(node_id, vm_name)` for `job_id`, if any.
pub async fn get_active_build_vm_by_job(
    db: &Db,
    job_id: Uuid,
) -> LabResult<Option<(String, String)>> {
    sqlx::query_as(
        "SELECT node_id, vm_name
         FROM active_build_vms
         WHERE job_id = $1
         ORDER BY created_at DESC
         LIMIT 1",
    )
    .bind(job_id)
    .fetch_optional(db)
    .await
    .db()
}
