//! Automatic worker node (`lab-node`) update orchestrator, fleet rolling coordinator,
//! startup recovery, and controller-hosted signed release store.
//!
//! Architecture invariants preserved:
//! - Controller sends only a validated target semver (`target_version`), never a download URL.
//! - Separate transient `quiescing` gate (never overloads `nodes.draining`; never holds
//!   `st.scheduler_lock` across RPCs).
//! - Point-of-no-return non-cancellable gate (`JobCtx::set_cancellable(false)`) before
//!   persisting `applying` and sending `ApplyUpdate`.
//! - Two-level verification (`boot_id` change + version match + `Doctor` baseline check +
//!   `provider.list()` + stability hold) before `ConfirmUpdate` or `RollbackUpdate`.
//! - Autonomous Level 1 rollback runs `Doctor` + `provider.list()` before deciding whether to
//!   restore `pre_update_draining`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use lab_core::{
    ApiError, DoctorCheckStatus, Job, JobKind, LabError, LabResult, MachineState, NodeCapabilities,
    NodeReleaseAsset, NodeRolloutState, NodeRolloutStatus, NodeRolloutTrigger, NodeStatus,
    NodeUpdateDrainMode, NodeUpdateMaintenanceWindow, NodeUpdateOverride, NodeUpdatePolicy,
    NodeUpdatePolicyMode, NodeUpdateState, NodeUpdateTrigger, NodeVersionStatus, ProviderKind,
    StartNodeRolloutRequest, TriggerNodeUpdateRequest, WebhookEventKind, WorkerUpdateBootReport,
};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;
use tokio::io::AsyncReadExt as _;
use tokio::sync::{Notify, broadcast};
use uuid::Uuid;

use crate::artifacts::{ArtifactByteStream, ArtifactStore, JobRpcBridge, node_release_key};
use crate::auth::CurrentUser;
use crate::db::{self, Db, NodeReleaseDbRecord, NodeUpdateDbRecord};
use crate::error::api_error;
use crate::events::Event;
use crate::jobs::JobCtx;
use crate::providers::{NodeHandle, compute_version_status};
use crate::state::AppState;

/// Supported `lab-node` release target triples.
pub const SUPPORTED_TARGET_TRIPLES: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
];

/// Maximum uploaded release binary size (256 MiB).
pub const MAX_RELEASE_BINARY_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum uploaded `.minisig` signature file size (64 KiB).
pub const MAX_RELEASE_MINISIG_BYTES: usize = 64 * 1024;
/// Environment variable specifying an optional controller-local fallback directory for
/// pre-staged signed releases (`<dir>/v<ver>/lab-node-v<ver>-<triple>[.minisig]`).
pub const NODE_RELEASES_DIR_ENV: &str = "LAB_NODE_RELEASES_DIR";

/// Six canonical progress steps for [`JobKind::UpdateNode`].
pub const UPDATE_NODE_STEPS: &[&str] = &[
    "Download and verify worker binary",
    "Drain node workloads",
    "Quiesce active connections",
    "Swap binary and restart worker",
    "Verify worker health",
    "Restore scheduling",
];

/// Notification published when a remote worker completes `Hello`/`Welcome` on `/api/node/ws`.
#[derive(Debug, Clone)]
pub struct NodeReconnectEvent {
    pub node_id: String,
    pub version: Option<String>,
    pub boot_id: Option<String>,
    pub update_report: Option<WorkerUpdateBootReport>,
    pub update_only: bool,
}

/// Configurable phase timeouts and poll intervals for [`NodeUpdateCoordinator`]
/// (production defaults match plan §3.3–3.4; tests can shorten them deterministically).
#[derive(Debug, Clone, Copy)]
pub struct UpdateTimingConfig {
    pub stage_timeout: Duration,
    pub quiesce_timeout: Duration,
    pub apply_timeout: Duration,
    pub restart_timeout: Duration,
    pub verify_timeout: Duration,
    pub stability_hold: Duration,
    pub poll_interval: Duration,
    pub policy_tick: Duration,
    pub restart_delay_ms: u64,
}

impl Default for UpdateTimingConfig {
    fn default() -> Self {
        Self {
            stage_timeout: Duration::from_secs(300),
            quiesce_timeout: Duration::from_secs(30),
            apply_timeout: Duration::from_secs(30),
            restart_timeout: Duration::from_secs(120),
            verify_timeout: Duration::from_secs(60),
            stability_hold: Duration::from_secs(10),
            poll_interval: Duration::from_millis(250),
            policy_tick: Duration::from_secs(60),
            restart_delay_ms: 250,
        }
    }
}

/// In-memory coordinator for single-node updates, reconnect signaling, restarting webhook
/// suppression, and the rolling fleet update / auto-policy background loop.
pub struct NodeUpdateCoordinator {
    restarting_nodes: RwLock<HashSet<String>>,
    connect_tx: broadcast::Sender<NodeReconnectEvent>,
    rollout_wake: Arc<Notify>,
    policy_wake: Arc<Notify>,
    timing: RwLock<UpdateTimingConfig>,
}

impl Default for NodeUpdateCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeUpdateCoordinator {
    /// Create a fresh coordinator with production timeouts.
    #[must_use]
    pub fn new() -> Self {
        let (connect_tx, _) = broadcast::channel(128);
        Self {
            restarting_nodes: RwLock::new(HashSet::new()),
            connect_tx,
            rollout_wake: Arc::new(Notify::new()),
            policy_wake: Arc::new(Notify::new()),
            timing: RwLock::new(UpdateTimingConfig::default()),
        }
    }

    /// Override phase timeouts (used by unit/integration tests for deterministic sub-second runs).
    pub fn set_timing(&self, cfg: UpdateTimingConfig) {
        *crate::write_unpoison(&self.timing) = cfg;
    }

    /// Read current timing configuration.
    #[must_use]
    pub fn timing(&self) -> UpdateTimingConfig {
        *crate::read_unpoison(&self.timing)
    }

    /// Returns `true` while `node_id` is inside its expected update restart grace window
    /// (suppresses spurious `NodeOffline`/`NodeOnline` webhooks).
    #[must_use]
    pub fn is_node_restarting(&self, node_id: &str) -> bool {
        crate::read_unpoison(&self.restarting_nodes).contains(node_id)
    }

    fn mark_restarting(&self, node_id: &str) {
        crate::write_unpoison(&self.restarting_nodes).insert(node_id.to_owned());
    }

    fn clear_restarting(&self, node_id: &str) {
        crate::write_unpoison(&self.restarting_nodes).remove(node_id);
    }

    /// Subscribe to worker reconnect events (call BEFORE sending `ApplyUpdate` to avoid races).
    #[must_use]
    pub fn subscribe_reconnects(&self) -> broadcast::Receiver<NodeReconnectEvent> {
        self.connect_tx.subscribe()
    }

    /// Deliver a worker `Connected` event from [`crate::state`] into waiting restart/recovery tasks
    /// and wake the automatic policy evaluator.
    pub fn notify_node_connected(&self, ev: NodeReconnectEvent) {
        let _ = self.connect_tx.send(ev);
        self.policy_wake.notify_one();
    }

    /// Wake the fleet rollout coordinator immediately.
    pub fn notify_rollout(&self) {
        self.rollout_wake.notify_one();
    }

    /// Wake the automatic policy evaluator immediately (e.g. after `PATCH /api/nodes/update-policy`).
    pub fn notify_policy_changed(&self) {
        self.policy_wake.notify_one();
    }
}

// =========================================================================================
// Controller-hosted signed release validation & storage (zero GitHub CI required)
// =========================================================================================

/// Validate a strict canonical semver version string (no leading `v`, no path separators).
pub fn validate_release_version(raw: &str) -> LabResult<semver::Version> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed != raw
        || trimmed.starts_with('v')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err(LabError::invalid(
            format!("Invalid release version {raw:?}"),
            Some("Use a semantic version such as \"0.4.0\" without a leading 'v'."),
        ));
    }
    let parsed = semver::Version::parse(trimmed).map_err(|e| {
        LabError::invalid(
            format!("Invalid semantic version {raw:?}: {e}"),
            Some("Use a valid semantic version such as \"0.4.0\"."),
        )
    })?;
    if parsed.to_string() != trimmed {
        return Err(LabError::invalid(
            format!("Non-canonical semantic version {raw:?}"),
            Some(&format!("Use canonical form \"{parsed}\".")),
        ));
    }
    Ok(parsed)
}

/// Validate a supported worker release target triple.
pub fn validate_target_triple(raw: &str) -> LabResult<&'static str> {
    SUPPORTED_TARGET_TRIPLES
        .iter()
        .copied()
        .find(|&t| t == raw.trim())
        .ok_or_else(|| {
            LabError::invalid(
                format!("Unsupported target triple {raw:?}"),
                Some(&format!(
                    "Supported triples: {}.",
                    SUPPORTED_TARGET_TRIPLES.join(", ")
                )),
            )
        })
}

/// Parse an exact release binary filename `lab-node-v<ver>-<triple>` into `(version, target_triple)`.
pub fn parse_release_filename(filename: &str) -> LabResult<(String, String)> {
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return Err(LabError::invalid(
            format!("Invalid release filename {filename:?}"),
            Some("Filename must match lab-node-v<version>-<target_triple>."),
        ));
    }
    let Some(rest) = filename.strip_prefix("lab-node-v") else {
        return Err(LabError::invalid(
            format!("Release filename {filename:?} must start with \"lab-node-v\""),
            Some("Expected format: lab-node-v<version>-<target_triple>."),
        ));
    };
    for &triple in SUPPORTED_TARGET_TRIPLES {
        let suffix = format!("-{triple}");
        if let Some(ver_str) = rest.strip_suffix(&suffix) {
            let parsed = validate_release_version(ver_str)?;
            return Ok((parsed.to_string(), triple.to_owned()));
        }
    }
    Err(LabError::invalid(
        format!("Release filename {filename:?} does not match a supported target triple"),
        Some(&format!(
            "Expected lab-node-v<version>-<triple> with triple in: {}.",
            SUPPORTED_TARGET_TRIPLES.join(", ")
        )),
    ))
}

/// Parse an asset path segment for `GET /api/node/releases/v{ver}/{asset}`, returning
/// `(target_triple, is_minisig)` while rejecting any path traversal or version mismatch.
pub fn parse_release_asset_name(version: &str, asset: &str) -> LabResult<(String, bool)> {
    let _ = validate_release_version(version)?;
    let (base, is_minisig) = match asset.strip_suffix(".minisig") {
        Some(stripped) => (stripped, true),
        None => (asset, false),
    };
    let (file_ver, triple) = parse_release_filename(base)?;
    if file_ver != version {
        return Err(LabError::invalid(
            format!("Asset filename version {file_ver:?} does not match URL version {version:?}"),
            None,
        ));
    }
    Ok((triple, is_minisig))
}

/// Verify ELF (Linux) or Mach-O (macOS) magic bytes on a candidate `lab-node` binary.
pub fn validate_release_binary_magic(target_triple: &str, header: &[u8]) -> LabResult<()> {
    if header.len() < 4 {
        return Err(LabError::invalid(
            "Release binary is truncated (fewer than 4 bytes)",
            None,
        ));
    }
    let magic = &header[..4];
    if target_triple.ends_with("-unknown-linux-gnu") {
        if magic != b"\x7fELF" {
            return Err(LabError::invalid(
                format!("Binary for {target_triple} does not start with ELF magic"),
                Some("Upload a compiled Linux ELF lab-node binary."),
            ));
        }
        return Ok(());
    }
    if target_triple == "aarch64-apple-darwin" {
        let is_macho = matches!(
            magic,
            [0xCF | 0xCE, 0xFA, 0xED, 0xFE]
                | [0xFE, 0xED, 0xFA, 0xCF | 0xCE]
                | [0xCA, 0xFE, 0xBA, 0xBE]
                | [0xBE, 0xBA, 0xFE, 0xCA]
        );
        if !is_macho {
            return Err(LabError::invalid(
                format!("Binary for {target_triple} does not start with Mach-O magic"),
                Some("Upload a compiled macOS Mach-O lab-node binary."),
            ));
        }
        return Ok(());
    }
    Err(LabError::invalid(
        format!("Unsupported target triple {target_triple:?}"),
        None,
    ))
}

/// Validate the 4-line pre-hashed Ed25519 Minisign `.minisig` structure and verify that its
/// signed trusted comment binds `version`, `target`, and `file` to the uploaded release.
pub fn validate_minisig(
    raw: &[u8],
    expected_version: &str,
    expected_triple: &str,
    expected_filename: &str,
) -> LabResult<()> {
    if raw.is_empty() || raw.len() > MAX_RELEASE_MINISIG_BYTES {
        return Err(LabError::invalid(
            format!(
                "Minisign file must be 1 to {MAX_RELEASE_MINISIG_BYTES} bytes (got {})",
                raw.len()
            ),
            Some("Upload the matching .minisig file produced by minisign -S -H."),
        ));
    }
    let text = std::str::from_utf8(raw).map_err(|_| {
        LabError::invalid(
            "Minisign file must be valid UTF-8 text",
            Some("Upload the plain-text .minisig signature file."),
        )
    })?;
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() != 4 {
        return Err(LabError::invalid(
            format!(
                "Minisign file must contain exactly 4 lines (got {})",
                lines.len()
            ),
            Some("Sign the binary with `deploy/release-node.sh` or `minisign -S -H`."),
        ));
    }
    if !lines[0].starts_with("untrusted comment:") {
        return Err(LabError::invalid(
            "Minisign line 1 must start with \"untrusted comment:\"",
            None,
        ));
    }
    let sig_bytes = BASE64_STD.decode(lines[1].trim()).map_err(|e| {
        LabError::invalid(format!("Minisign line 2 is not valid base64: {e}"), None)
    })?;
    if sig_bytes.len() != 74 {
        return Err(LabError::invalid(
            format!(
                "Minisign signature payload must decode to 74 bytes (got {})",
                sig_bytes.len()
            ),
            None,
        ));
    }
    if &sig_bytes[..2] != b"ED" {
        return Err(LabError::invalid(
            "Minisign signature must use pre-hashed Ed25519 (algorithm header 'ED')",
            Some("Re-sign with `minisign -S -H` (legacy non-prehashed signatures are rejected)."),
        ));
    }
    let Some(trusted_body) = lines[2].strip_prefix("trusted comment:") else {
        return Err(LabError::invalid(
            "Minisign line 3 must start with \"trusted comment:\"",
            None,
        ));
    };
    let mut kv: HashMap<&str, &str> = HashMap::new();
    for field in trusted_body.trim().split('\t') {
        if let Some((k, v)) = field.split_once(':') {
            kv.insert(k.trim(), v.trim());
        }
    }
    if kv.get("version").copied() != Some(expected_version)
        || kv.get("target").copied() != Some(expected_triple)
        || kv.get("file").copied() != Some(expected_filename)
    {
        return Err(LabError::invalid(
            format!(
                "Minisign trusted comment must bind version:{expected_version}, target:{expected_triple}, and file:{expected_filename}"
            ),
            Some(
                "Ensure the .minisig matches the exact uploaded binary and was signed with `deploy/release-node.sh`.",
            ),
        ));
    }
    let global_sig = BASE64_STD.decode(lines[3].trim()).map_err(|e| {
        LabError::invalid(format!("Minisign line 4 is not valid base64: {e}"), None)
    })?;
    if global_sig.len() != 64 {
        return Err(LabError::invalid(
            format!(
                "Minisign global signature must decode to 64 bytes (got {})",
                global_sig.len()
            ),
            None,
        ));
    }
    Ok(())
}

/// Validate a staged release binary + `.minisig` pair on disk, compute SHA-256, upload both to
/// `artifacts`, and upsert metadata into PostgreSQL `node_releases`.
///
/// Shared by `POST /api/nodes/releases` and `labd node release import <binary> <minisig>`.
pub async fn store_node_release_from_paths(
    db: &Db,
    artifacts: &Arc<dyn ArtifactStore>,
    filename: &str,
    binary_path: &Path,
    minisig_bytes: &[u8],
    uploaded_by: Option<Uuid>,
) -> LabResult<NodeReleaseAsset> {
    let (version, target_triple) = parse_release_filename(filename)?;
    validate_minisig(minisig_bytes, &version, &target_triple, filename)?;

    // Stream binary off disk to verify size cap, magic bytes, and SHA-256 without loading 256 MiB into RAM.
    let mut file = tokio::fs::File::open(binary_path).await.map_err(|e| {
        LabError::invalid(
            format!(
                "Couldn't open release binary {}: {e}",
                binary_path.display()
            ),
            None,
        )
    })?;
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let mut header = Vec::with_capacity(16);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|e| LabError::backend(format!("Couldn't read release binary: {e}"), None))?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(n as u64);
        if total_bytes > MAX_RELEASE_BINARY_BYTES {
            return Err(LabError::invalid(
                format!("Release binary exceeds maximum size of {MAX_RELEASE_BINARY_BYTES} bytes"),
                None,
            ));
        }
        if header.len() < 16 {
            let take = (16 - header.len()).min(n);
            header.extend_from_slice(&buf[..take]);
        }
        hasher.update(&buf[..n]);
    }
    if total_bytes == 0 {
        return Err(LabError::invalid("Release binary is empty", None));
    }
    validate_release_binary_magic(&target_triple, &header)?;
    let sha256 = hex::encode(hasher.finalize());

    let bin_key = node_release_key(&version, filename)?;
    let sig_filename = format!("{filename}.minisig");
    let sig_key = node_release_key(&version, &sig_filename)?;

    // Stage .minisig in a 0600 temp file so ArtifactStore::put_local_file works uniformly for LocalFS & R2.
    let sig_bytes_owned = minisig_bytes.to_vec();
    let sig_tmp =
        tokio::task::spawn_blocking(move || -> std::io::Result<tempfile::NamedTempFile> {
            use std::io::Write as _;
            let mut tmp = tempfile::NamedTempFile::new()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))?;
            }
            tmp.write_all(&sig_bytes_owned)?;
            tmp.as_file().sync_all()?;
            Ok(tmp)
        })
        .await
        .map_err(|e| LabError::Other(format!("minisig staging task failed: {e}").into()))?
        .map_err(|e| LabError::backend(format!("Couldn't stage .minisig temp file: {e}"), None))?;

    artifacts.put_local_file(&bin_key, binary_path).await?;
    if let Err(e) = artifacts.put_local_file(&sig_key, sig_tmp.path()).await {
        let _ = artifacts.delete(&bin_key).await;
        return Err(e);
    }

    let rec = NodeReleaseDbRecord {
        version,
        target_triple,
        filename: filename.to_owned(),
        sha256,
        size_bytes: total_bytes,
        object_key: bin_key,
        uploaded_by,
        uploaded_at: db::now(),
    };
    db::upsert_node_release(db, &rec).await?;
    Ok(rec.to_api())
}

/// Resolve a release binary or `.minisig` download stream for `GET /api/node/releases/v{ver}/{asset}`.
///
/// Checks `st.artifacts` first, then falls back to optional `LAB_NODE_RELEASES_DIR` (`<dir>/v<ver>/<asset>`)
/// with strict path validation and zero traversal.
pub async fn resolve_release_download(
    st: &AppState,
    version: &str,
    asset: &str,
) -> LabResult<Option<(u64, ArtifactByteStream)>> {
    let (_triple, _is_minisig) = parse_release_asset_name(version, asset)?;
    let key = node_release_key(version, asset)?;

    if let Some(found) = st.artifacts.get_stream(&key).await? {
        return Ok(Some(found));
    }

    if let Some(dir_os) = std::env::var_os(NODE_RELEASES_DIR_ENV) {
        let base_dir = PathBuf::from(dir_os);
        if !base_dir.as_os_str().is_empty()
            && let Some(stream) = open_fallback_release_file(&base_dir, version, asset).await?
        {
            return Ok(Some(stream));
        }
    }

    Ok(None)
}

async fn open_fallback_release_file(
    base_dir: &Path,
    version: &str,
    asset: &str,
) -> LabResult<Option<(u64, ArtifactByteStream)>> {
    let base = base_dir.to_path_buf();
    let candidate = base.join(format!("v{version}")).join(asset);
    let verified_path = tokio::task::spawn_blocking(move || -> Option<PathBuf> {
        let canon_base = std::fs::canonicalize(&base).ok()?;
        let canon_file = std::fs::canonicalize(&candidate).ok()?;
        if !canon_file.starts_with(&canon_base) {
            return None;
        }
        let meta = std::fs::metadata(&canon_file).ok()?;
        meta.is_file().then_some(canon_file)
    })
    .await
    .map_err(|e| LabError::Other(format!("release dir check failed: {e}").into()))?;

    let Some(path) = verified_path else {
        return Ok(None);
    };
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|e| LabError::backend(format!("Couldn't stat {}: {e}", path.display()), None))?;
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| LabError::backend(format!("Couldn't open {}: {e}", path.display()), None))?;
    let stream = tokio_util::io::ReaderStream::new(file);
    Ok(Some((meta.len(), Box::pin(stream))))
}

// =========================================================================================
// Pure validation helpers (target version, drain mode, UTC maintenance window)
// =========================================================================================

/// Validate a requested update target version against the controller version and node's current
/// version. Enforces strict `target > current` (no remote downgrade) and controller compat band.
pub fn validate_target_version(
    node_current: Option<&str>,
    requested_target: Option<&str>,
    controller_version: &str,
) -> LabResult<String> {
    let raw_target = requested_target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(controller_version);
    let target = validate_release_version(raw_target)?;

    if compute_version_status(Some(&target.to_string()), controller_version, None)
        == NodeVersionStatus::Incompatible
    {
        return Err(LabError::invalid(
            format!(
                "Target version {target} is not semver-compatible with controller {controller_version}"
            ),
            Some("Choose a version within the controller's compatibility band."),
        )
        .on_field("target_version"));
    }

    if let Some(cur_str) = node_current.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(cur) = semver::Version::parse(cur_str)
        && target <= cur
    {
        return Err(LabError::invalid(
            format!(
                "Target version {target} must be newer than current worker version {cur} (remote downgrade is not allowed)"
            ),
            Some("Omit target_version to update to the controller version, or specify a newer compatible patch."),
        )
        .on_field("target_version"));
    }

    Ok(target.to_string())
}

/// Resolve provider-aware effective drain mode, rejecting unsupported combinations (`400 Invalid`).
pub fn resolve_effective_drain_mode(
    provider: ProviderKind,
    capabilities: &NodeCapabilities,
    requested: NodeUpdateDrainMode,
) -> LabResult<NodeUpdateDrainMode> {
    match requested {
        NodeUpdateDrainMode::Auto => Ok(match provider {
            ProviderKind::Tart => NodeUpdateDrainMode::WaitIdle,
            ProviderKind::Libvirt | ProviderKind::Container => NodeUpdateDrainMode::Quiesce,
        }),
        NodeUpdateDrainMode::Quiesce => {
            if provider == ProviderKind::Tart {
                return Err(LabError::invalid(
                    "Drain mode 'quiesce' is not supported on macOS Tart nodes because running Tart VMs do not survive worker restarts",
                    Some("Use 'auto', 'wait_idle', 'hibernate_vms', or 'stop_vms' instead."),
                )
                .on_field("drain_mode"));
            }
            Ok(NodeUpdateDrainMode::Quiesce)
        }
        NodeUpdateDrainMode::HibernateVms => {
            if !capabilities.hibernate {
                return Err(LabError::invalid(
                    "This compute node does not support VM hibernation",
                    Some("Use 'auto', 'wait_idle', or 'stop_vms' instead."),
                )
                .on_field("drain_mode"));
            }
            Ok(NodeUpdateDrainMode::HibernateVms)
        }
        NodeUpdateDrainMode::WaitIdle | NodeUpdateDrainMode::StopVms => Ok(requested),
    }
}

/// Validate a [`NodeUpdatePolicy`] before saving it to PostgreSQL `settings`.
pub fn validate_policy(policy: &NodeUpdatePolicy) -> LabResult<()> {
    if !(1..=10).contains(&policy.max_concurrent) {
        return Err(LabError::invalid(
            format!(
                "max_concurrent must be between 1 and 10 (got {})",
                policy.max_concurrent
            ),
            None,
        )
        .on_field("max_concurrent"));
    }
    if !(30..=86_400).contains(&policy.drain_timeout_secs) {
        return Err(LabError::invalid(
            format!(
                "drain_timeout_secs must be between 30 and 86400 seconds (got {})",
                policy.drain_timeout_secs
            ),
            None,
        )
        .on_field("drain_timeout_secs"));
    }
    if let Some(ref w) = policy.maintenance_window {
        if w.start_hour_utc > 23 {
            return Err(LabError::invalid(
                format!("start_hour_utc must be 0..=23 (got {})", w.start_hour_utc),
                None,
            )
            .on_field("maintenance_window"));
        }
        if !(1..=24).contains(&w.duration_hours) {
            return Err(LabError::invalid(
                format!("duration_hours must be 1..=24 (got {})", w.duration_hours),
                None,
            )
            .on_field("maintenance_window"));
        }
        if w.days.iter().any(|&d| d > 6) {
            return Err(LabError::invalid(
                "maintenance_window.days entries must be 0 (Sunday) through 6 (Saturday)",
                None,
            )
            .on_field("maintenance_window"));
        }
    }
    Ok(())
}

/// Returns `true` if `now_utc` falls inside `window` (or if `window` is `None` or disabled).
///
/// Supports windows that wrap across midnight UTC (e.g. start 22:00 UTC, duration 6h spans
/// 22:00..24:00 on day D and 00:00..04:00 on day (D+1) % 7).
#[must_use]
pub fn is_in_maintenance_window(
    now_utc: OffsetDateTime,
    window: Option<&NodeUpdateMaintenanceWindow>,
) -> bool {
    let Some(w) = window else {
        return true;
    };
    if !w.enabled {
        return true;
    }
    let duration = u16::from(w.duration_hours.clamp(1, 24));
    if duration >= 24 && w.days.is_empty() {
        return true;
    }
    let today = now_utc.weekday().number_days_from_sunday();
    let yesterday = (today + 6) % 7;
    let hour = u16::from(now_utc.hour());
    let start = u16::from(w.start_hour_utc.min(23));
    let end = start + duration;

    let day_allowed = |d: u8| w.days.is_empty() || w.days.contains(&d);

    if end <= 24 {
        day_allowed(today) && hour >= start && hour < end
    } else {
        // Wraps past midnight UTC: [start, 24) on `today` OR [0, end - 24) on `today` when `yesterday` was allowed.
        let in_evening = day_allowed(today) && hour >= start;
        let in_morning = day_allowed(yesterday) && hour < (end - 24);
        in_evening || in_morning
    }
}

// =========================================================================================
// Single-node update trigger & state machine
// =========================================================================================

/// Trigger a single-node update (`POST /api/nodes/{id}/update` or fleet rollout worker slot).
pub async fn trigger_node_update(
    st: &AppState,
    user: Option<&CurrentUser>,
    node_id: &str,
    req: TriggerNodeUpdateRequest,
    rollout_id: Option<Uuid>,
    trigger: NodeUpdateTrigger,
) -> LabResult<Job> {
    let handle = st
        .nodes
        .get(node_id)
        .ok_or_else(|| LabError::not_found(format!("Compute node '{node_id}'")))?;
    if !handle.is_remote() {
        return Err(LabError::unsupported_with_hint(
            "Remote worker updates",
            "Only enrolled remote lab-node workers can be updated remotely.",
        ));
    }
    if !handle.is_online() {
        return Err(LabError::conflict(
            format!("Compute node '{}' is offline", handle.display_name()),
            Some("Wait for the worker node to reconnect before updating it."),
        ));
    }
    let caps = handle.capabilities();
    if !caps.remote_update {
        return Err(LabError::unsupported_with_hint(
            format!(
                "Remote updates on node '{}' (remote_update capability is disabled)",
                handle.display_name()
            ),
            "Run `sudo lab-node service install` on Linux (or reinstall to ~/.local/share/lab-node/bin on macOS) to enable remote updates, or upgrade manually with `lab-node upgrade`.",
        ));
    }
    if handle.update_policy() == NodeUpdateOverride::Pinned && !req.force_pinned {
        let reason = handle
            .update_hold_reason()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        return Err(LabError::conflict(
            format!("Node '{}' is pinned{reason}", handle.display_name()),
            Some("Unpin the node or pass force_pinned = true to override the pin."),
        ));
    }

    let policy = db::get_node_update_policy(&st.db).await?;
    let to_version = validate_target_version(
        handle.version().as_deref(),
        req.target_version.as_deref(),
        env!("CARGO_PKG_VERSION"),
    )?;
    let requested_drain = req.drain_mode.unwrap_or(policy.drain_mode);
    let effective_drain = resolve_effective_drain_mode(handle.kind, &caps, requested_drain)?;

    if db::get_active_node_update(&st.db, node_id).await?.is_some() {
        return Err(LabError::conflict(
            format!(
                "An update is already in progress on node '{}'",
                handle.display_name()
            ),
            Some("Wait for the current update to complete or cancel it first."),
        ));
    }

    let update_id = Uuid::new_v4();
    let now_ts = db::now();
    let from_version = handle.version();
    let pre_boot_id = handle.boot_id();
    let pre_update_draining = handle.is_draining();

    let rec = NodeUpdateDbRecord {
        id: update_id,
        node_id: node_id.to_owned(),
        rollout_id,
        job_id: None,
        trigger,
        state: NodeUpdateState::Queued,
        from_version: from_version.clone(),
        to_version: to_version.clone(),
        drain_mode: requested_drain,
        pre_update_draining,
        pre_boot_id: pre_boot_id.clone(),
        staged_sha256: None,
        hibernated_machine_ids: Vec::new(),
        error: None,
        started_at: now_ts,
        updated_at: now_ts,
        finished_at: None,
    };
    db::insert_node_update(&st.db, &rec).await?;

    let steps: Vec<String> = UPDATE_NODE_STEPS.iter().map(|s| (*s).to_owned()).collect();
    let msg = format!("Updating {} to v{to_version}", handle.display_name());

    let st_work = st.clone();
    let st_cancel = st.clone();
    let node_id_work = node_id.to_owned();
    let node_id_cancel = node_id.to_owned();
    let to_ver_work = to_version.clone();
    let from_ver_work = from_version.clone();
    let user_id = user.map(|u| u.0.id);
    let user_owned = user.map(|u| u.0.clone());
    let drain_timeout = Duration::from_secs(u64::from(policy.drain_timeout_secs));
    let auto_cordon = policy.auto_cordon;
    let retry_failed = req.retry_failed;
    let force_disconnect_consoles = req.force_disconnect_consoles;

    let job_res = st
        .jobs
        .submit_for_nodes_with_steps(
            JobKind::UpdateNode,
            None,
            vec![node_id.to_owned()],
            user_id,
            msg,
            steps,
            Some(Box::new(move |_cancel_ctx| {
                Box::pin(async move {
                    cleanup_cancelled_update(&st_cancel, update_id, &node_id_cancel).await;
                })
            })),
            move |ctx| async move {
                run_node_update_job(
                    st_work,
                    ctx,
                    UpdateExecutionParams {
                        update_id,
                        rollout_id,
                        node_id: node_id_work,
                        from_version: from_ver_work,
                        to_version: to_ver_work,
                        effective_drain,
                        drain_timeout,
                        auto_cordon,
                        retry_failed,
                        force_disconnect_consoles,
                        actor: user_owned,
                    },
                )
                .await
            },
        )
        .await;

    let job = match job_res {
        Ok(j) => j,
        Err(e) => {
            let api_err = api_error(&e);
            let _ = db::update_node_update(
                &st.db,
                update_id,
                NodeUpdateState::Failed,
                None,
                None,
                None,
                None,
                Some(&api_err),
                Some(db::now()),
            )
            .await;
            return Err(e);
        }
    };

    let _ = db::update_node_update(
        &st.db,
        update_id,
        NodeUpdateState::Queued,
        Some(job.id),
        None,
        None,
        None,
        None,
        None,
    )
    .await;
    handle.set_active_update(
        Some(NodeUpdateState::Queued),
        Some(to_version.clone()),
        Some(job.id),
    );
    st.events.send(Event::Node(handle.node_info()));

    let audit_detail = serde_json::json!({
        "update_id": update_id,
        "job_id": job.id,
        "from_version": from_version,
        "to_version": to_version,
        "drain_mode": requested_drain,
        "effective_drain_mode": effective_drain,
        "trigger": trigger,
        "rollout_id": rollout_id,
        "retry_failed": retry_failed,
        "force_pinned": req.force_pinned,
        "force_disconnect_consoles": force_disconnect_consoles,
    });
    if let Some(u) = user {
        let _ = db::audit(
            &st.db,
            Some(&u.0),
            "node.update.start",
            "node",
            Some(node_id.to_owned()),
            u.audit_detail(audit_detail),
        )
        .await;
    } else {
        let _ = db::audit_system(
            &st.db,
            "node.update.start",
            "node",
            Some(node_id.to_owned()),
            audit_detail,
        )
        .await;
    }

    Ok(job)
}

struct UpdateExecutionParams {
    update_id: Uuid,
    rollout_id: Option<Uuid>,
    node_id: String,
    from_version: Option<String>,
    to_version: String,
    effective_drain: NodeUpdateDrainMode,
    drain_timeout: Duration,
    auto_cordon: bool,
    retry_failed: bool,
    force_disconnect_consoles: bool,
    actor: Option<lab_core::User>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "single atomic transition helper updating DB, NodeHandle, and SSE"
)]
async fn set_update_state(
    st: &AppState,
    handle: &NodeHandle,
    update_id: Uuid,
    job_id: Uuid,
    state: NodeUpdateState,
    to_version: &str,
    staged_sha256: Option<&str>,
    hibernated_ids: Option<&[Uuid]>,
    error: Option<&ApiError>,
) -> LabResult<()> {
    let finished_at = state.is_terminal().then(db::now);
    db::update_node_update(
        &st.db,
        update_id,
        state,
        Some(job_id),
        None,
        staged_sha256,
        hibernated_ids,
        error,
        finished_at,
    )
    .await?;
    if state.is_active() {
        handle.set_active_update(Some(state), Some(to_version.to_owned()), Some(job_id));
    } else {
        handle.set_active_update(None, None, None);
    }
    st.events.send(Event::Node(handle.node_info()));
    Ok(())
}

async fn set_draining_persisted(st: &AppState, handle: &NodeHandle, draining: bool) {
    if let Ok(Some(rec)) = db::set_node_draining(&st.db, &handle.id, draining).await {
        handle.apply_record(&rec);
    } else {
        handle.set_draining(draining);
    }
    st.events.send(Event::Node(handle.node_info()));
}

async fn cleanup_cancelled_update(st: &AppState, update_id: Uuid, node_id: &str) {
    let Ok(Some(rec)) = db::get_node_update(&st.db, update_id).await else {
        return;
    };
    if rec.state.is_terminal() || !rec.state.is_cancellable() {
        return;
    }
    st.node_updates.clear_restarting(node_id);
    if let Some(handle) = st.nodes.get(node_id) {
        handle.set_quiescing(false);
        set_draining_persisted(st, &handle, rec.pre_update_draining).await;
        handle.set_active_update(None, None, None);
        st.events.send(Event::Node(handle.node_info()));
    } else {
        let _ = db::set_node_draining(&st.db, node_id, rec.pre_update_draining).await;
    }
    let _ = db::update_node_update(
        &st.db,
        update_id,
        NodeUpdateState::Cancelled,
        None,
        None,
        None,
        None,
        None,
        Some(db::now()),
    )
    .await;
    let _ = db::audit_system(
        &st.db,
        "node.update.cancelled",
        "node",
        Some(node_id.to_owned()),
        serde_json::json!({
            "update_id": update_id,
            "to_version": rec.to_version,
        }),
    )
    .await;
    st.node_updates.notify_rollout();
}

async fn capture_doctor_fail_ids(handle: &NodeHandle) -> HashSet<String> {
    match handle.doctor().await {
        Ok(resp) => resp
            .checks
            .into_iter()
            .filter(|c| c.status == DoctorCheckStatus::Fail)
            .map(|c| c.id)
            .collect(),
        Err(_) => HashSet::new(),
    }
}

async fn run_node_update_job(st: AppState, ctx: JobCtx, p: UpdateExecutionParams) -> LabResult<()> {
    let timing = st.node_updates.timing();
    let handle = st
        .nodes
        .get(&p.node_id)
        .ok_or_else(|| LabError::not_found(format!("Compute node '{}'", p.node_id)))?;
    let session = handle.v2_session().ok_or_else(|| {
        LabError::unsupported("Remote updates require a Protocol v2 worker session")
    })?;

    let mut pre_update_draining = handle.is_draining();
    let mut cordoned = false;
    let pre_boot_id = handle.boot_id();
    let baseline_fails = capture_doctor_fail_ids(&handle).await;

    let fail_before_apply = |err: LabError, cordoned_now: bool, pre_draining: bool| {
        let st = st.clone();
        let handle = handle.clone();
        let p_id = p.update_id;
        let p_node = p.node_id.clone();
        let p_rollout = p.rollout_id;
        let p_to = p.to_version.clone();
        let job_id = ctx.id();
        async move {
            st.node_updates.clear_restarting(&p_node);
            handle.set_quiescing(false);
            if cordoned_now {
                set_draining_persisted(&st, &handle, pre_draining).await;
            }
            let api_err = api_error(&err);
            let _ = set_update_state(
                &st,
                &handle,
                p_id,
                job_id,
                NodeUpdateState::Failed,
                &p_to,
                None,
                None,
                Some(&api_err),
            )
            .await;
            record_failure_side_effects(&st, &handle, p_id, p_rollout, &p_to, &api_err, false)
                .await;
            Err(err)
        }
    };

    // -------------------------------------------------------------------------
    // Step 0: Staging (download & verify binary before disrupting workloads)
    // -------------------------------------------------------------------------
    ctx.step(0, Some(0.05)).await?;
    set_update_state(
        &st,
        &handle,
        p.update_id,
        ctx.id(),
        NodeUpdateState::Staging,
        &p.to_version,
        None,
        None,
        None,
    )
    .await?;

    let bridge = JobRpcBridge::start(&ctx, 0, UPDATE_NODE_STEPS.len());
    let staged_res = session
        .stage_update(
            p.update_id,
            &p.to_version,
            p.retry_failed,
            timing.stage_timeout,
            bridge.options(),
        )
        .await;
    bridge.finish().await;

    if ctx.cancellation().is_cancelled() {
        return Err(LabError::conflict("Update cancelled during staging", None));
    }
    let staged = match staged_res {
        Ok(s) => s,
        Err(e) => return fail_before_apply(e, false, pre_update_draining).await,
    };

    if staged.already_installed {
        ctx.step(5, Some(1.0)).await?;
        let now_ts = db::now();
        set_update_state(
            &st,
            &handle,
            p.update_id,
            ctx.id(),
            NodeUpdateState::Succeeded,
            &p.to_version,
            Some(&staged.sha256),
            None,
            None,
        )
        .await?;
        if let Ok(Some(rec)) =
            db::record_node_update_outcome(&st.db, &p.node_id, Some(now_ts), None, true).await
        {
            handle.apply_record(&rec);
            st.events.send(Event::Node(handle.node_info()));
        }
        on_update_succeeded(&st, &handle, &p, now_ts).await;
        return Ok(());
    }

    // -------------------------------------------------------------------------
    // Step 1: Drain workloads (cordon node preserving pre_update_draining)
    // -------------------------------------------------------------------------
    ctx.step(1, Some(0.25)).await?;
    pre_update_draining = handle.is_draining();
    let _ = db::set_node_update_pre_draining(&st.db, p.update_id, pre_update_draining).await;
    set_update_state(
        &st,
        &handle,
        p.update_id,
        ctx.id(),
        NodeUpdateState::Draining,
        &p.to_version,
        Some(&staged.sha256),
        None,
        None,
    )
    .await?;

    if p.auto_cordon && !pre_update_draining {
        set_draining_persisted(&st, &handle, true).await;
        cordoned = true;
    }

    let mut hibernated_ids: Vec<Uuid> = Vec::new();
    match p.effective_drain {
        NodeUpdateDrainMode::HibernateVms => {
            match drain_vms_on_node(&st, &ctx, &handle, true).await {
                Ok(ids) => {
                    hibernated_ids = ids;
                    let _ = db::update_node_update(
                        &st.db,
                        p.update_id,
                        NodeUpdateState::Draining,
                        Some(ctx.id()),
                        None,
                        None,
                        Some(&hibernated_ids),
                        None,
                        None,
                    )
                    .await;
                }
                Err(e) => return fail_before_apply(e, cordoned, pre_update_draining).await,
            }
        }
        NodeUpdateDrainMode::StopVms => {
            if let Err(e) = drain_vms_on_node(&st, &ctx, &handle, false).await {
                return fail_before_apply(e, cordoned, pre_update_draining).await;
            }
        }
        NodeUpdateDrainMode::Auto
        | NodeUpdateDrainMode::Quiesce
        | NodeUpdateDrainMode::WaitIdle => {}
    }

    let wait_for_zero_vms = !matches!(p.effective_drain, NodeUpdateDrainMode::Quiesce);
    let drain_deadline = Instant::now() + p.drain_timeout;
    loop {
        if ctx.cancellation().is_cancelled() {
            return Err(LabError::conflict("Update cancelled while draining", None));
        }
        let active_jobs = st.jobs.active_jobs_on_node(&p.node_id, Some(ctx.id()));
        let active_streams = if p.force_disconnect_consoles {
            0
        } else {
            let node_machines = db::list_machines_on_node(&st.db, &p.node_id)
                .await
                .unwrap_or_default();
            let machine_ids: Vec<Uuid> = node_machines.iter().map(|m| m.id).collect();
            handle
                .active_stream_count()
                .saturating_add(st.active_consoles.active_count_for_machines(&machine_ids))
        };
        let running_vms = if wait_for_zero_vms {
            count_running_vms_on_node(&st, &handle).await
        } else {
            0
        };
        if active_jobs == 0 && active_streams == 0 && running_vms == 0 {
            break;
        }
        if Instant::now() >= drain_deadline {
            let err = LabError::conflict(
                format!(
                    "Timed out draining node '{}' (active_jobs={active_jobs}, active_streams={active_streams}, running_vms={running_vms})",
                    handle.display_name()
                ),
                Some(
                    "Wait for active workloads/consoles to finish or choose a different drain mode.",
                ),
            );
            return fail_before_apply(err, cordoned, pre_update_draining).await;
        }
        tokio::select! {
            () = ctx.cancellation().cancelled() => {
                return Err(LabError::conflict("Update cancelled while draining", None));
            }
            () = tokio::time::sleep(timing.poll_interval) => {}
        }
    }

    // -------------------------------------------------------------------------
    // Step 2: Quiesce active connections (brief scheduler_lock critical section)
    // -------------------------------------------------------------------------
    ctx.step(2, Some(0.45)).await?;
    set_update_state(
        &st,
        &handle,
        p.update_id,
        ctx.id(),
        NodeUpdateState::Quiescing,
        &p.to_version,
        None,
        None,
        None,
    )
    .await?;

    {
        // Hold scheduler_lock ONLY to flip the in-memory quiesce flag atomically against concurrent placements.
        let _sched_guard = st.scheduler_lock.lock().await;
        handle.set_quiescing(true);
    }

    let quiesce_deadline = Instant::now() + timing.quiesce_timeout;
    loop {
        if ctx.cancellation().is_cancelled() {
            handle.set_quiescing(false);
            return Err(LabError::conflict("Update cancelled while quiescing", None));
        }
        let active_jobs = st.jobs.active_jobs_on_node(&p.node_id, Some(ctx.id()));
        let active_rpcs = handle.active_rpc_count();
        let active_streams = if p.force_disconnect_consoles {
            0
        } else {
            handle.active_stream_count()
        };
        if active_jobs == 0 && active_rpcs == 0 && active_streams == 0 {
            break;
        }
        if Instant::now() >= quiesce_deadline {
            let err = LabError::conflict(
                format!(
                    "Timed out quiescing node '{}' (active_jobs={active_jobs}, active_rpcs={active_rpcs}, active_streams={active_streams})",
                    handle.display_name()
                ),
                Some("Retry once active RPCs or console streams close."),
            );
            return fail_before_apply(err, cordoned, pre_update_draining).await;
        }
        tokio::select! {
            () = ctx.cancellation().cancelled() => {
                handle.set_quiescing(false);
                return Err(LabError::conflict("Update cancelled while quiescing", None));
            }
            () = tokio::time::sleep(timing.poll_interval) => {}
        }
    }

    // -------------------------------------------------------------------------
    // Step 3: Apply & Restart — POINT OF NO RETURN (disable user cancellation!)
    // -------------------------------------------------------------------------
    ctx.set_cancellable(false);
    ctx.step(3, Some(0.60)).await?;
    let mut reconnect_rx = st.node_updates.subscribe_reconnects();
    st.node_updates.mark_restarting(&p.node_id);

    set_update_state(
        &st,
        &handle,
        p.update_id,
        ctx.id(),
        NodeUpdateState::Applying,
        &p.to_version,
        None,
        None,
        None,
    )
    .await?;

    let apply_res = session
        .apply_update(
            p.update_id,
            &p.to_version,
            &staged.sha256,
            timing.restart_delay_ms,
            timing.apply_timeout,
        )
        .await;
    if let Err(e) = apply_res {
        return fail_before_apply(e, cordoned, pre_update_draining).await;
    }

    set_update_state(
        &st,
        &handle,
        p.update_id,
        ctx.id(),
        NodeUpdateState::Restarting,
        &p.to_version,
        None,
        None,
        None,
    )
    .await?;
    ctx.update(
        format!(
            "Waiting for {} to restart on v{}",
            handle.display_name(),
            p.to_version
        ),
        Some(0.70),
    )
    .await?;

    let reconnect = wait_for_node_restart(
        &st,
        &handle,
        &mut reconnect_rx,
        p.update_id,
        pre_boot_id.as_deref(),
        &p.to_version,
        timing.restart_timeout,
    )
    .await;

    match reconnect {
        RestartOutcome::BootedNewVersion => {}
        RestartOutcome::AutonomousRollback { reason } => {
            st.node_updates.clear_restarting(&p.node_id);
            handle.set_quiescing(false);
            let err = LabError::backend(
                format!(
                    "Worker '{}' rolled back automatically after failing boot: {reason}",
                    handle.display_name()
                ),
                Some("Inspect the worker logs and run diagnostics before retrying."),
            );
            let api_err = api_error(&err);
            handle_autonomous_rollback(
                &st,
                &handle,
                p.update_id,
                Some(ctx.id()),
                p.rollout_id,
                &p.to_version,
                pre_update_draining,
                &api_err,
            )
            .await;
            return Err(err);
        }
        RestartOutcome::TimedOut => {
            st.node_updates.clear_restarting(&p.node_id);
            handle.set_quiescing(false);
            // Keep cordoned (draining = true) on restart timeout.
            let err = LabError::backend(
                format!(
                    "Timed out waiting for '{}' to reconnect after applying v{}",
                    handle.display_name(),
                    p.to_version
                ),
                Some("Check the worker host service status and logs."),
            );
            let api_err = api_error(&err);
            let _ = set_update_state(
                &st,
                &handle,
                p.update_id,
                ctx.id(),
                NodeUpdateState::Failed,
                &p.to_version,
                None,
                None,
                Some(&api_err),
            )
            .await;
            record_failure_side_effects(
                &st,
                &handle,
                p.update_id,
                p.rollout_id,
                &p.to_version,
                &api_err,
                false,
            )
            .await;
            if !handle.is_online() {
                let display = handle.display_name();
                st.webhooks.emit_with(
                    st.db.clone(),
                    st.secrets.clone(),
                    st.shutdown.clone(),
                    &st.tracker,
                    WebhookEventKind::NodeOffline,
                    format!("Compute node '{display}' offline"),
                    format!(
                        "Worker node '{display}' ({}) did not reconnect after update.",
                        p.node_id
                    ),
                    serde_json::json!({
                        "node_id": p.node_id,
                        "node_name": display,
                        "reason": "update_restart_timeout",
                    }),
                );
            }
            return Err(err);
        }
        RestartOutcome::Shutdown => {
            // Leave row in `restarting` for startup recovery when labd comes back!
            return Err(LabError::conflict(
                "Controller shutting down during worker restart",
                None,
            ));
        }
    }

    // -------------------------------------------------------------------------
    // Step 4: Level 2 Controller Verification
    // -------------------------------------------------------------------------
    st.node_updates.clear_restarting(&p.node_id);
    // Clear transient quiesce so Doctor & provider.list() RPCs run while nodes.draining stays true.
    handle.set_quiescing(false);
    ctx.step(4, Some(0.82)).await?;
    set_update_state(
        &st,
        &handle,
        p.update_id,
        ctx.id(),
        NodeUpdateState::Verifying,
        &p.to_version,
        None,
        None,
        None,
    )
    .await?;

    let verify_res = tokio::time::timeout(
        timing.verify_timeout,
        run_level2_verification(
            &st,
            &handle,
            &p.to_version,
            &baseline_fails,
            timing.stability_hold,
            timing.poll_interval,
        ),
    )
    .await;

    let verify_outcome = match verify_res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(reason)) => Err(reason),
        Err(_) => Err("Post-update verification timed out".to_owned()),
    };

    if let Err(reason) = verify_outcome {
        let rollback_ok = session
            .rollback_update(p.update_id, &reason, Duration::from_secs(30))
            .await
            .is_ok();
        let final_state = if rollback_ok {
            NodeUpdateState::RolledBack
        } else {
            NodeUpdateState::Failed
        };
        let err = LabError::backend(
            format!(
                "Post-update verification failed on '{}': {reason}",
                handle.display_name()
            ),
            Some("Node has been kept cordoned; inspect diagnostics before re-enabling scheduling."),
        );
        let api_err = api_error(&err);
        let _ = set_update_state(
            &st,
            &handle,
            p.update_id,
            ctx.id(),
            final_state,
            &p.to_version,
            None,
            None,
            Some(&api_err),
        )
        .await;
        record_failure_side_effects(
            &st,
            &handle,
            p.update_id,
            p.rollout_id,
            &p.to_version,
            &api_err,
            rollback_ok,
        )
        .await;
        return Err(err);
    }

    // ConfirmUpdate on worker (cleans up .lab-node.prev + pending-verify.json).
    if let Err(e) = session
        .confirm_update(p.update_id, Duration::from_secs(30))
        .await
    {
        tracing::warn!(
            node_id = %p.node_id,
            update_id = %p.update_id,
            error = %e,
            "ConfirmUpdate RPC failed after verification passed"
        );
    }

    // -------------------------------------------------------------------------
    // Step 5: Restore scheduling & auto-resume hibernated VMs
    // -------------------------------------------------------------------------
    ctx.step(5, Some(0.95)).await?;
    if cordoned {
        set_draining_persisted(&st, &handle, pre_update_draining).await;
    }
    let now_ts = db::now();
    set_update_state(
        &st,
        &handle,
        p.update_id,
        ctx.id(),
        NodeUpdateState::Succeeded,
        &p.to_version,
        None,
        None,
        None,
    )
    .await?;
    if let Ok(Some(rec)) =
        db::record_node_update_outcome(&st.db, &p.node_id, Some(now_ts), None, true).await
    {
        handle.apply_record(&rec);
        st.events.send(Event::Node(handle.node_info()));
    }

    if !hibernated_ids.is_empty() {
        resume_hibernated_vms(&st, &handle, &hibernated_ids).await;
    }

    on_update_succeeded(&st, &handle, &p, now_ts).await;
    Ok(())
}

enum RestartOutcome {
    BootedNewVersion,
    AutonomousRollback { reason: String },
    TimedOut,
    Shutdown,
}

async fn wait_for_node_restart(
    st: &AppState,
    handle: &NodeHandle,
    reconnect_rx: &mut broadcast::Receiver<NodeReconnectEvent>,
    update_id: Uuid,
    pre_boot_id: Option<&str>,
    to_version: &str,
    timeout: Duration,
) -> RestartOutcome {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        // Also inspect live snapshot in case reconnect raced with subscription or lagged.
        if let Some(session) = handle.v2_session() {
            let snap = session.snapshot();
            if snap.status == NodeStatus::Online {
                if let Some(WorkerUpdateBootReport::RolledBack {
                    update_id: rid,
                    reason,
                    ..
                }) = snap.update_report
                    && rid == update_id
                {
                    return RestartOutcome::AutonomousRollback { reason };
                }
                let boot_changed = match (pre_boot_id, snap.boot_id.as_deref()) {
                    (Some(old), Some(new)) => old != new,
                    (None, Some(_)) => true,
                    _ => false,
                };
                if boot_changed && snap.version.as_deref() == Some(to_version) {
                    return RestartOutcome::BootedNewVersion;
                }
            }
        }

        tokio::select! {
            () = st.shutdown.cancelled() => return RestartOutcome::Shutdown,
            () = tokio::time::sleep_until(deadline) => return RestartOutcome::TimedOut,
            ev = reconnect_rx.recv() => {
                match ev {
                    Ok(sig) if sig.node_id == handle.id => {
                        if let Some(WorkerUpdateBootReport::RolledBack {
                            update_id: rid,
                            reason,
                            ..
                        }) = sig.update_report
                            && rid == update_id
                        {
                            return RestartOutcome::AutonomousRollback { reason };
                        }
                        let boot_changed = match (pre_boot_id, sig.boot_id.as_deref()) {
                            (Some(old), Some(new)) => old != new,
                            (None, Some(_)) => true,
                            _ => false,
                        };
                        if boot_changed && sig.version.as_deref() == Some(to_version) {
                            return RestartOutcome::BootedNewVersion;
                        }
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return RestartOutcome::Shutdown,
                }
            }
        }
    }
}

async fn run_level2_verification(
    st: &AppState,
    handle: &NodeHandle,
    to_version: &str,
    baseline_fails: &HashSet<String>,
    stability_hold: Duration,
    poll_interval: Duration,
) -> Result<(), String> {
    if !handle.is_online() {
        return Err("Worker disconnected before verification".to_owned());
    }
    if handle.version().as_deref() != Some(to_version) {
        return Err(format!(
            "Worker reported version {:?} instead of expected {to_version}",
            handle.version()
        ));
    }
    if handle.is_update_only() {
        return Err("Worker reconnected in restricted update_only mode".to_owned());
    }

    let doc = handle
        .doctor()
        .await
        .map_err(|e| format!("Doctor RPC failed: {e}"))?;
    let new_fails: Vec<String> = doc
        .checks
        .iter()
        .filter(|c| c.status == DoctorCheckStatus::Fail && !baseline_fails.contains(&c.id))
        .map(|c| c.id.clone())
        .collect();
    if doc.exit_code == 2 || !new_fails.is_empty() {
        return Err(format!(
            "Doctor check failed (exit_code={}, new_failures={:?}): {}",
            doc.exit_code, new_fails, doc.summary
        ));
    }

    handle
        .provider()
        .list()
        .await
        .map_err(|e| format!("Hypervisor provider.list() failed: {e}"))?;

    // Trigger reconciler to reconcile surviving KVM VMs immediately.
    st.reconcile.notify_one();

    // Stability hold: ensure the new worker stays connected without flapping.
    let hold_deadline = Instant::now() + stability_hold;
    while Instant::now() < hold_deadline {
        if !handle.is_online() {
            return Err("Worker disconnected during post-update stability window".to_owned());
        }
        let step = poll_interval.min(hold_deadline.saturating_duration_since(Instant::now()));
        if step.is_zero() {
            break;
        }
        tokio::select! {
            () = st.shutdown.cancelled() => return Err("Controller shutting down".to_owned()),
            () = tokio::time::sleep(step) => {}
        }
    }

    if !handle.is_online() {
        return Err("Worker disconnected before confirmation".to_owned());
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "autonomous rollback handler reconciles DB, doctor, rollout, and webhooks"
)]
async fn handle_autonomous_rollback(
    st: &AppState,
    handle: &NodeHandle,
    update_id: Uuid,
    job_id: Option<Uuid>,
    rollout_id: Option<Uuid>,
    to_version: &str,
    pre_update_draining: bool,
    api_err: &ApiError,
) {
    let _ = db::update_node_update(
        &st.db,
        update_id,
        NodeUpdateState::RolledBack,
        job_id,
        None,
        None,
        None,
        Some(api_err),
        Some(db::now()),
    )
    .await;
    handle.set_active_update(None, None, None);

    // Run Doctor + provider.list() on the restored old binary before restoring pre_update_draining.
    let restored_healthy = match handle.doctor().await {
        Ok(doc) if doc.exit_code != 2 => handle.provider().list().await.is_ok(),
        _ => false,
    };
    if restored_healthy {
        set_draining_persisted(st, handle, pre_update_draining).await;
    } else {
        set_draining_persisted(st, handle, true).await;
    }

    record_failure_side_effects(st, handle, update_id, rollout_id, to_version, api_err, true).await;
}

async fn record_failure_side_effects(
    st: &AppState,
    handle: &NodeHandle,
    update_id: Uuid,
    rollout_id: Option<Uuid>,
    to_version: &str,
    api_err: &ApiError,
    rolled_back: bool,
) {
    if let Ok(Some(rec)) =
        db::record_node_update_outcome(&st.db, &handle.id, None, Some(api_err), false).await
    {
        handle.apply_record(&rec);
    } else {
        handle.set_last_update(None, Some(api_err.clone()));
    }
    st.events.send(Event::Node(handle.node_info()));

    let display = handle.display_name();
    let _ = db::audit_system(
        &st.db,
        "node.update.failed",
        "node",
        Some(handle.id.clone()),
        serde_json::json!({
            "update_id": update_id,
            "rollout_id": rollout_id,
            "to_version": to_version,
            "rolled_back": rolled_back,
            "error": api_err,
        }),
    )
    .await;

    st.webhooks.emit_with(
        st.db.clone(),
        st.secrets.clone(),
        st.shutdown.clone(),
        &st.tracker,
        WebhookEventKind::NodeUpdateFailed,
        format!("Node update failed on '{display}'"),
        format!(
            "Updating '{display}' to v{to_version} failed{}: {}",
            if rolled_back { " (rolled back)" } else { "" },
            api_err.message
        ),
        serde_json::json!({
            "node_id": handle.id,
            "node_name": display,
            "update_id": update_id,
            "rollout_id": rollout_id,
            "to_version": to_version,
            "rolled_back": rolled_back,
            "error": api_err.message,
        }),
    );

    // Pause active rollout if this update belongs to it and `pause_on_failure` is true.
    if let Some(rid) = rollout_id
        && let Ok(Some(mut rollout)) = db::get_node_rollout(&st.db, rid).await
        && rollout.state == NodeRolloutState::Running
    {
        rollout.failed_node_id = Some(handle.id.clone());
        rollout.last_error = Some(api_err.clone());
        rollout.updated_at = db::now();
        if rollout.pause_on_failure {
            rollout.state = NodeRolloutState::Paused;
            rollout.pause_reason = Some("node_failed".to_owned());
            let _ = db::update_node_rollout(&st.db, &rollout).await;
            st.events.send(Event::NodeRollout(rollout.clone()));
            let _ = db::audit_system(
                &st.db,
                "node.rollout.pause",
                "node_rollout",
                Some(rid.to_string()),
                serde_json::json!({
                    "reason": "node_failed",
                    "failed_node_id": handle.id,
                }),
            )
            .await;
        } else {
            if !rollout.skipped_node_ids.contains(&handle.id) {
                rollout.skipped_node_ids.push(handle.id.clone());
            }
            let _ = db::update_node_rollout(&st.db, &rollout).await;
            st.events.send(Event::NodeRollout(rollout));
        }
    }
    st.node_updates.notify_rollout();
}

async fn on_update_succeeded(
    st: &AppState,
    handle: &NodeHandle,
    p: &UpdateExecutionParams,
    completed_at: OffsetDateTime,
) {
    let display = handle.display_name();
    let detail = serde_json::json!({
        "update_id": p.update_id,
        "rollout_id": p.rollout_id,
        "from_version": p.from_version,
        "to_version": p.to_version,
        "completed_at": completed_at,
    });
    if let Some(ref actor) = p.actor {
        let _ = db::audit(
            &st.db,
            Some(actor),
            "node.update.succeeded",
            "node",
            Some(p.node_id.clone()),
            detail,
        )
        .await;
    } else {
        let _ = db::audit_system(
            &st.db,
            "node.update.succeeded",
            "node",
            Some(p.node_id.clone()),
            detail,
        )
        .await;
    }

    st.webhooks.emit_with(
        st.db.clone(),
        st.secrets.clone(),
        st.shutdown.clone(),
        &st.tracker,
        WebhookEventKind::NodeUpdateSucceeded,
        format!("Node '{display}' updated to v{}", p.to_version),
        format!(
            "Worker node '{display}' ({}) successfully updated to v{}.",
            p.node_id, p.to_version
        ),
        serde_json::json!({
            "node_id": p.node_id,
            "node_name": display,
            "update_id": p.update_id,
            "from_version": p.from_version,
            "to_version": p.to_version,
        }),
    );

    if let Some(rid) = p.rollout_id
        && let Ok(Some(mut rollout)) = db::get_node_rollout(&st.db, rid).await
    {
        if !rollout.completed_node_ids.contains(&p.node_id) {
            rollout.completed_node_ids.push(p.node_id.clone());
        }
        rollout.updated_at = db::now();
        let _ = db::update_node_rollout(&st.db, &rollout).await;
        st.events.send(Event::NodeRollout(rollout));
    }
    st.node_updates.notify_rollout();
}

async fn count_running_vms_on_node(st: &AppState, handle: &NodeHandle) -> u32 {
    let db_running = db::list_machines_on_node(&st.db, &handle.id)
        .await
        .map_or(0, |list| {
            list.into_iter()
                .filter(|m| {
                    matches!(
                        m.state,
                        MachineState::Running | MachineState::Starting | MachineState::Creating
                    )
                })
                .count() as u32
        });
    let cap_running = handle.capacity().map_or(0, |c| c.running_vms);
    db_running.max(cap_running)
}

async fn drain_vms_on_node(
    st: &AppState,
    ctx: &JobCtx,
    handle: &NodeHandle,
    hibernate: bool,
) -> LabResult<Vec<Uuid>> {
    let machines = db::list_machines_on_node(&st.db, &handle.id).await?;
    let provider = handle.provider();
    let mut hibernated = Vec::new();
    for m in machines {
        if m.imported || m.state != MachineState::Running {
            continue;
        }
        if hibernate {
            let _ = ctx
                .log(format!("Hibernating {} before worker update", m.name))
                .await;
            let ops = provider.require_machine_ops()?;
            ops.hibernate(&m.backend_ref).await?;
            let _ = db::set_machine_state(&st.db, m.id, &MachineState::Hibernated, None).await;
            if let Ok(Some(updated)) = db::get_machine(&st.db, m.id).await {
                st.events.send(Event::Machine(updated));
            }
            hibernated.push(m.id);
        } else {
            let _ = ctx
                .log(format!("Stopping {} before worker update", m.name))
                .await;
            let _ = db::set_machine_state(
                &st.db,
                m.id,
                &MachineState::Stopping,
                m.ip_address.as_deref(),
            )
            .await;
            provider.stop(&m.backend_ref, false).await?;
            let _ = db::set_machine_state(&st.db, m.id, &MachineState::Stopped, None).await;
            if let Ok(Some(updated)) = db::get_machine(&st.db, m.id).await {
                st.events.send(Event::Machine(updated));
            }
        }
    }
    Ok(hibernated)
}

async fn resume_hibernated_vms(st: &AppState, handle: &NodeHandle, machine_ids: &[Uuid]) {
    let provider = handle.provider();
    for &mid in machine_ids {
        let Ok(Some(m)) = db::get_machine(&st.db, mid).await else {
            continue;
        };
        if m.state != MachineState::Hibernated {
            continue;
        }
        match provider.start(&m.backend_ref).await {
            Ok(()) => {
                let _ = db::set_machine_state(&st.db, mid, &MachineState::Running, None).await;
                if let Ok(Some(updated)) = db::get_machine(&st.db, mid).await {
                    st.events.send(Event::Machine(updated));
                }
            }
            Err(e) => {
                tracing::warn!(
                    machine_id = %mid,
                    node_id = %handle.id,
                    error = %e,
                    "failed to auto-resume hibernated VM after worker update"
                );
            }
        }
    }
}

// =========================================================================================
// Fleet rolling coordinator, pause/resume/cancel, auto policy & startup recovery
// =========================================================================================

/// Start a rolling fleet update across explicit `req.node_ids` or all eligible outdated nodes.
pub async fn start_rollout(
    st: &AppState,
    user: Option<&CurrentUser>,
    req: StartNodeRolloutRequest,
    trigger: NodeRolloutTrigger,
) -> LabResult<NodeRolloutStatus> {
    if db::get_active_node_rollout(&st.db).await?.is_some() {
        return Err(LabError::conflict(
            "A fleet node update rollout is already active",
            Some("Pause, resume, or cancel the active rollout first."),
        ));
    }

    let policy = db::get_node_update_policy(&st.db).await?;
    let target_version = validate_target_version(
        None,
        req.target_version.as_deref(),
        env!("CARGO_PKG_VERSION"),
    )?;
    let drain_mode = req.drain_mode.unwrap_or(policy.drain_mode);

    let candidate_ids: Vec<String> = if let Some(explicit) = req.node_ids {
        let mut dedup = Vec::new();
        for id in explicit {
            let trimmed = id.trim();
            if trimmed.is_empty() {
                continue;
            }
            if st.nodes.get(trimmed).is_none() {
                return Err(LabError::not_found(format!("Compute node '{trimmed}'")));
            }
            if !dedup.iter().any(|x| x == trimmed) {
                dedup.push(trimmed.to_owned());
            }
        }
        dedup
    } else {
        st.nodes
            .list()
            .into_iter()
            .filter(|h| {
                h.is_remote()
                    && h.is_online()
                    && h.capabilities().remote_update
                    && h.update_policy() != NodeUpdateOverride::Pinned
                    && node_needs_version(h, &target_version)
            })
            .map(|h| h.id.clone())
            .collect()
    };

    if candidate_ids.is_empty() {
        return Err(LabError::conflict(
            "No eligible compute nodes need an update",
            Some("Ensure worker nodes are online, unpinned, and support remote updates."),
        ));
    }

    let now_ts = db::now();
    let rollout = NodeRolloutStatus {
        id: Uuid::new_v4(),
        state: NodeRolloutState::Running,
        trigger,
        target_version: target_version.clone(),
        drain_mode,
        max_concurrent: policy.max_concurrent.clamp(1, 10),
        pause_on_failure: policy.pause_on_failure,
        node_ids: candidate_ids.clone(),
        completed_node_ids: Vec::new(),
        skipped_node_ids: Vec::new(),
        failed_node_id: None,
        pause_reason: None,
        last_error: None,
        created_by: user.map(|u| u.0.id),
        created_at: now_ts,
        updated_at: now_ts,
        finished_at: None,
    };

    db::insert_node_rollout(&st.db, &rollout).await?;
    st.events.send(Event::NodeRollout(rollout.clone()));

    let detail = serde_json::json!({
        "rollout_id": rollout.id,
        "target_version": target_version,
        "drain_mode": drain_mode,
        "node_ids": candidate_ids,
        "trigger": trigger,
    });
    if let Some(u) = user {
        let _ = db::audit(
            &st.db,
            Some(&u.0),
            "node.rollout.start",
            "node_rollout",
            Some(rollout.id.to_string()),
            u.audit_detail(detail),
        )
        .await;
    } else {
        let _ = db::audit_system(
            &st.db,
            "node.rollout.start",
            "node_rollout",
            Some(rollout.id.to_string()),
            detail,
        )
        .await;
    }

    st.node_updates.notify_rollout();
    Ok(rollout)
}

/// Pause the currently running fleet rollout (human admin only).
pub async fn pause_rollout(st: &AppState, user: &CurrentUser) -> LabResult<NodeRolloutStatus> {
    let mut rollout = db::get_active_node_rollout(&st.db)
        .await?
        .ok_or_else(|| LabError::conflict("No active fleet rollout to pause", None))?;
    if rollout.state == NodeRolloutState::Paused {
        return Ok(rollout);
    }
    rollout.state = NodeRolloutState::Paused;
    rollout.pause_reason = Some("paused_by_admin".to_owned());
    rollout.updated_at = db::now();
    db::update_node_rollout(&st.db, &rollout).await?;
    st.events.send(Event::NodeRollout(rollout.clone()));

    let _ = db::audit(
        &st.db,
        Some(&user.0),
        "node.rollout.pause",
        "node_rollout",
        Some(rollout.id.to_string()),
        user.audit_detail(serde_json::json!({ "reason": "paused_by_admin" })),
    )
    .await;
    Ok(rollout)
}

/// Resume a paused fleet rollout (human admin only).
pub async fn resume_rollout(st: &AppState, user: &CurrentUser) -> LabResult<NodeRolloutStatus> {
    let mut rollout = db::get_active_node_rollout(&st.db)
        .await?
        .ok_or_else(|| LabError::conflict("No active fleet rollout to resume", None))?;
    if rollout.state == NodeRolloutState::Running {
        return Ok(rollout);
    }
    // If the rollout paused because a node failed, move that failed node to skipped so resuming
    // advances cleanly through the remaining fleet without immediately looping on the broken host.
    if let Some(ref failed) = rollout.failed_node_id
        && !rollout.completed_node_ids.contains(failed)
        && !rollout.skipped_node_ids.contains(failed)
    {
        rollout.skipped_node_ids.push(failed.clone());
    }
    rollout.state = NodeRolloutState::Running;
    rollout.pause_reason = None;
    rollout.updated_at = db::now();
    db::update_node_rollout(&st.db, &rollout).await?;
    st.events.send(Event::NodeRollout(rollout.clone()));

    let _ = db::audit(
        &st.db,
        Some(&user.0),
        "node.rollout.resume",
        "node_rollout",
        Some(rollout.id.to_string()),
        user.audit_detail(serde_json::json!({ "rollout_id": rollout.id })),
    )
    .await;
    st.node_updates.notify_rollout();
    Ok(rollout)
}

/// Cancel the active fleet rollout (human admin only). Cancels any cancellable child update jobs;
/// already-applying child updates finish safely on their own.
pub async fn cancel_rollout(st: &AppState, user: &CurrentUser) -> LabResult<NodeRolloutStatus> {
    let mut rollout = db::get_active_node_rollout(&st.db)
        .await?
        .ok_or_else(|| LabError::conflict("No active fleet rollout to cancel", None))?;
    let now_ts = db::now();
    rollout.state = NodeRolloutState::Cancelled;
    rollout.pause_reason = Some("cancelled_by_admin".to_owned());
    rollout.updated_at = now_ts;
    rollout.finished_at = Some(now_ts);
    db::update_node_rollout(&st.db, &rollout).await?;
    st.events.send(Event::NodeRollout(rollout.clone()));

    if let Ok(updates) = db::list_rollout_node_updates(&st.db, rollout.id).await {
        for upd in updates {
            if upd.state.is_cancellable()
                && let Some(job_id) = upd.job_id
            {
                let _ = st.jobs.cancel(job_id);
            }
        }
    }

    let _ = db::audit(
        &st.db,
        Some(&user.0),
        "node.rollout.cancel",
        "node_rollout",
        Some(rollout.id.to_string()),
        user.audit_detail(serde_json::json!({ "rollout_id": rollout.id })),
    )
    .await;
    st.node_updates.notify_rollout();
    Ok(rollout)
}

fn node_needs_version(handle: &NodeHandle, target_version: &str) -> bool {
    let Ok(target) = semver::Version::parse(target_version) else {
        return false;
    };
    match handle
        .version()
        .and_then(|v| semver::Version::parse(v.trim()).ok())
    {
        Some(cur) => target > cur,
        None => false,
    }
}

/// Run one coordinator pass advancing any active rollout or evaluating automatic policy rollouts.
pub async fn step_coordinator_once(st: &AppState) -> LabResult<()> {
    // 1. Advance active rollout if present.
    if let Some(mut rollout) = db::get_active_node_rollout(&st.db).await? {
        if rollout.state != NodeRolloutState::Running {
            return Ok(());
        }
        let updates = db::list_rollout_node_updates(&st.db, rollout.id).await?;
        let active_nodes: HashSet<String> = updates
            .iter()
            .filter(|u| u.state.is_active())
            .map(|u| u.node_id.clone())
            .collect();
        let mut active_count = active_nodes.len();
        let max_concurrent = rollout.max_concurrent.clamp(1, 10) as usize;
        let mut changed = false;

        for node_id in rollout.node_ids.clone() {
            if rollout.completed_node_ids.contains(&node_id)
                || rollout.skipped_node_ids.contains(&node_id)
                || active_nodes.contains(&node_id)
            {
                continue;
            }
            if active_count >= max_concurrent {
                break;
            }
            let Some(handle) = st.nodes.get(&node_id) else {
                rollout.skipped_node_ids.push(node_id);
                changed = true;
                continue;
            };
            if !handle.is_remote()
                || !handle.is_online()
                || !handle.capabilities().remote_update
                || handle.update_policy() == NodeUpdateOverride::Pinned
                || !node_needs_version(&handle, &rollout.target_version)
            {
                rollout.skipped_node_ids.push(node_id);
                changed = true;
                continue;
            }
            // Pool availability guard for automatic rollouts: when >= 2 online schedulable nodes
            // share `(provider, arch)`, never update the last available node simultaneously.
            if rollout.trigger == NodeRolloutTrigger::Auto
                && !pool_has_spare_capacity(st, &handle, &active_nodes)
            {
                continue;
            }

            let req = TriggerNodeUpdateRequest {
                target_version: Some(rollout.target_version.clone()),
                drain_mode: Some(rollout.drain_mode),
                force_pinned: false,
                force_disconnect_consoles: false,
                retry_failed: false,
            };
            let upd_trigger = match rollout.trigger {
                NodeRolloutTrigger::Auto => NodeUpdateTrigger::Auto,
                NodeRolloutTrigger::Manual => NodeUpdateTrigger::Rollout,
            };
            match trigger_node_update(st, None, &node_id, req, Some(rollout.id), upd_trigger).await
            {
                Ok(_) => {
                    active_count += 1;
                }
                Err(LabError::Conflict { .. }) => {
                    // Busy or already updating; leave pending or skip on next pass.
                }
                Err(e) => {
                    tracing::warn!(node_id = %node_id, error = %e, "skipping ineligible node in rollout");
                    rollout.skipped_node_ids.push(node_id);
                    changed = true;
                }
            }
        }

        let all_accounted = rollout.node_ids.iter().all(|id| {
            rollout.completed_node_ids.contains(id) || rollout.skipped_node_ids.contains(id)
        });
        if all_accounted && active_count == 0 {
            let now_ts = db::now();
            rollout.state = NodeRolloutState::Completed;
            rollout.updated_at = now_ts;
            rollout.finished_at = Some(now_ts);
            db::update_node_rollout(&st.db, &rollout).await?;
            st.events.send(Event::NodeRollout(rollout.clone()));
            let _ = db::audit_system(
                &st.db,
                "node.rollout.complete",
                "node_rollout",
                Some(rollout.id.to_string()),
                serde_json::json!({
                    "completed": rollout.completed_node_ids.len(),
                    "skipped": rollout.skipped_node_ids.len(),
                    "target_version": rollout.target_version,
                }),
            )
            .await;
        } else if changed {
            rollout.updated_at = db::now();
            db::update_node_rollout(&st.db, &rollout).await?;
            st.events.send(Event::NodeRollout(rollout));
        }
        return Ok(());
    }

    // 2. Evaluate automatic policy when no rollout is active.
    let policy = db::get_node_update_policy(&st.db).await?;
    if !is_in_maintenance_window(
        OffsetDateTime::now_utc(),
        policy.maintenance_window.as_ref(),
    ) {
        return Ok(());
    }

    let ctrl_ver = env!("CARGO_PKG_VERSION");
    let mut auto_targets = Vec::new();
    for handle in st.nodes.list() {
        if !handle.is_remote() || !handle.is_online() || !handle.capabilities().remote_update {
            continue;
        }
        let effective_auto = match handle.update_policy() {
            NodeUpdateOverride::Auto => true,
            NodeUpdateOverride::Inherit => policy.mode == NodeUpdatePolicyMode::Auto,
            NodeUpdateOverride::Manual | NodeUpdateOverride::Pinned => false,
        };
        if !effective_auto || !node_needs_version(&handle, ctrl_ver) {
            continue;
        }
        if db::get_active_node_update(&st.db, &handle.id)
            .await?
            .is_some()
        {
            continue;
        }
        if db::has_recent_failed_update_for_version(&st.db, &handle.id, ctrl_ver).await? {
            continue;
        }
        auto_targets.push(handle.id.clone());
    }

    if !auto_targets.is_empty() {
        let req = StartNodeRolloutRequest {
            node_ids: Some(auto_targets),
            target_version: Some(ctrl_ver.to_owned()),
            drain_mode: Some(policy.drain_mode),
        };
        if let Err(e) = start_rollout(st, None, req, NodeRolloutTrigger::Auto).await {
            tracing::debug!(error = %e, "auto rollout start deferred");
        }
    }
    Ok(())
}

fn pool_has_spare_capacity(
    st: &AppState,
    candidate: &NodeHandle,
    currently_updating: &HashSet<String>,
) -> bool {
    let provider = candidate.kind;
    let arch = candidate.arch();
    let peers: Vec<_> = st
        .nodes
        .list()
        .into_iter()
        .filter(|h| h.is_remote() && h.is_online() && h.kind == provider && h.arch() == arch)
        .collect();
    if peers.len() < 2 {
        return true;
    }
    let remaining_available = peers
        .iter()
        .filter(|h| {
            h.id != candidate.id
                && !currently_updating.contains(&h.id)
                && h.is_schedulable()
                && !h.is_draining()
                && !h.is_quiescing()
        })
        .count();
    remaining_available >= 1
}

/// Recover interrupted `node_updates` and `node_rollouts` at controller startup under `LeaderLock`.
pub async fn recover_on_startup(st: &AppState) -> LabResult<()> {
    let active_updates = db::list_active_node_updates(&st.db).await?;
    for rec in active_updates {
        if rec.state.is_cancellable() {
            // `queued|staging|draining|quiescing`: mark cancelled and restore pre_update_draining.
            let _ = db::update_node_update(
                &st.db,
                rec.id,
                NodeUpdateState::Cancelled,
                None,
                None,
                None,
                None,
                None,
                Some(db::now()),
            )
            .await;
            if let Some(handle) = st.nodes.get(&rec.node_id) {
                handle.set_quiescing(false);
                set_draining_persisted(st, &handle, rec.pre_update_draining).await;
                handle.set_active_update(None, None, None);
                st.events.send(Event::Node(handle.node_info()));
            } else {
                let _ = db::set_node_draining(&st.db, &rec.node_id, rec.pre_update_draining).await;
            }
            tracing::info!(
                update_id = %rec.id,
                node_id = %rec.node_id,
                prev_state = %rec.state,
                "cancelled interrupted pre-apply node update on controller startup"
            );
        } else {
            // `applying|restarting|verifying`: spawn tracked recovery watcher.
            if let Some(handle) = st.nodes.get(&rec.node_id) {
                handle.set_active_update(Some(rec.state), Some(rec.to_version.clone()), rec.job_id);
            }
            let st_bg = st.clone();
            st.tracker.spawn(async move {
                recover_in_flight_update(st_bg, rec).await;
            });
        }
    }

    if let Some(mut rollout) = db::get_active_node_rollout(&st.db).await?
        && rollout.state == NodeRolloutState::Running
        && rollout.trigger == NodeRolloutTrigger::Manual
    {
        rollout.state = NodeRolloutState::Paused;
        rollout.pause_reason = Some("controller_restarted".to_owned());
        rollout.updated_at = db::now();
        let _ = db::update_node_rollout(&st.db, &rollout).await;
        st.events.send(Event::NodeRollout(rollout));
    }

    Ok(())
}

async fn recover_in_flight_update(st: AppState, rec: NodeUpdateDbRecord) {
    let timing = st.node_updates.timing();
    let Some(handle) = st.nodes.get(&rec.node_id) else {
        let err = ApiError {
            code: "not_found".into(),
            message: "Compute node was removed before update recovery completed".into(),
            hint: None,
            field: None,
        };
        let _ = db::update_node_update(
            &st.db,
            rec.id,
            NodeUpdateState::Failed,
            None,
            None,
            None,
            None,
            Some(&err),
            Some(db::now()),
        )
        .await;
        return;
    };

    let mut reconnect_rx = st.node_updates.subscribe_reconnects();
    st.node_updates.mark_restarting(&rec.node_id);

    let outcome = wait_for_node_restart(
        &st,
        &handle,
        &mut reconnect_rx,
        rec.id,
        rec.pre_boot_id.as_deref(),
        &rec.to_version,
        timing.restart_timeout,
    )
    .await;

    st.node_updates.clear_restarting(&rec.node_id);
    handle.set_quiescing(false);

    match outcome {
        RestartOutcome::BootedNewVersion => {
            let verify_res = tokio::time::timeout(
                timing.verify_timeout,
                run_level2_verification(
                    &st,
                    &handle,
                    &rec.to_version,
                    &HashSet::new(),
                    timing.stability_hold,
                    timing.poll_interval,
                ),
            )
            .await;
            match verify_res {
                Ok(Ok(())) => {
                    if let Some(session) = handle.v2_session() {
                        let _ = session
                            .confirm_update(rec.id, Duration::from_secs(30))
                            .await;
                    }
                    set_draining_persisted(&st, &handle, rec.pre_update_draining).await;
                    let now_ts = db::now();
                    let _ = db::update_node_update(
                        &st.db,
                        rec.id,
                        NodeUpdateState::Succeeded,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(now_ts),
                    )
                    .await;
                    handle.set_active_update(None, None, None);
                    if let Ok(Some(node_rec)) = db::record_node_update_outcome(
                        &st.db,
                        &rec.node_id,
                        Some(now_ts),
                        None,
                        true,
                    )
                    .await
                    {
                        handle.apply_record(&node_rec);
                    }
                    st.events.send(Event::Node(handle.node_info()));
                    if !rec.hibernated_machine_ids.is_empty() {
                        resume_hibernated_vms(&st, &handle, &rec.hibernated_machine_ids).await;
                    }
                    let _ = db::audit_system(
                        &st.db,
                        "node.update.succeeded",
                        "node",
                        Some(rec.node_id.clone()),
                        serde_json::json!({
                            "update_id": rec.id,
                            "to_version": rec.to_version,
                            "recovered_after_restart": true,
                        }),
                    )
                    .await;
                    st.node_updates.notify_rollout();
                }
                Ok(Err(reason)) => {
                    let rolled_back = if let Some(session) = handle.v2_session() {
                        session
                            .rollback_update(rec.id, &reason, Duration::from_secs(30))
                            .await
                            .is_ok()
                    } else {
                        false
                    };
                    let err = ApiError {
                        code: "backend".into(),
                        message: format!("Recovered update verification failed: {reason}"),
                        hint: None,
                        field: None,
                    };
                    let state = if rolled_back {
                        NodeUpdateState::RolledBack
                    } else {
                        NodeUpdateState::Failed
                    };
                    let _ = db::update_node_update(
                        &st.db,
                        rec.id,
                        state,
                        None,
                        None,
                        None,
                        None,
                        Some(&err),
                        Some(db::now()),
                    )
                    .await;
                    handle.set_active_update(None, None, None);
                    record_failure_side_effects(
                        &st,
                        &handle,
                        rec.id,
                        rec.rollout_id,
                        &rec.to_version,
                        &err,
                        rolled_back,
                    )
                    .await;
                }
                Err(_) => {
                    let err = ApiError {
                        code: "backend".into(),
                        message: "Recovered update verification timed out".into(),
                        hint: None,
                        field: None,
                    };
                    let _ = db::update_node_update(
                        &st.db,
                        rec.id,
                        NodeUpdateState::Failed,
                        None,
                        None,
                        None,
                        None,
                        Some(&err),
                        Some(db::now()),
                    )
                    .await;
                    handle.set_active_update(None, None, None);
                    record_failure_side_effects(
                        &st,
                        &handle,
                        rec.id,
                        rec.rollout_id,
                        &rec.to_version,
                        &err,
                        false,
                    )
                    .await;
                }
            }
        }
        RestartOutcome::AutonomousRollback { reason } => {
            let err = ApiError {
                code: "backend".into(),
                message: format!("Worker rolled back autonomously: {reason}"),
                hint: None,
                field: None,
            };
            handle_autonomous_rollback(
                &st,
                &handle,
                rec.id,
                rec.job_id,
                rec.rollout_id,
                &rec.to_version,
                rec.pre_update_draining,
                &err,
            )
            .await;
        }
        RestartOutcome::TimedOut => {
            let err = ApiError {
                code: "backend".into(),
                message: "Timed out waiting for worker reconnect during startup recovery".into(),
                hint: None,
                field: None,
            };
            let _ = db::update_node_update(
                &st.db,
                rec.id,
                NodeUpdateState::Failed,
                None,
                None,
                None,
                None,
                Some(&err),
                Some(db::now()),
            )
            .await;
            handle.set_active_update(None, None, None);
            record_failure_side_effects(
                &st,
                &handle,
                rec.id,
                rec.rollout_id,
                &rec.to_version,
                &err,
                false,
            )
            .await;
        }
        RestartOutcome::Shutdown => {}
    }
}

/// Spawn the background fleet rollout & automatic update policy coordinator loop in `st.tracker`.
pub fn spawn(st: &AppState) {
    let st_bg = st.clone();
    st.tracker.spawn(async move {
        let rollout_wake = st_bg.node_updates.rollout_wake.clone();
        let policy_wake = st_bg.node_updates.policy_wake.clone();
        loop {
            if let Err(e) = step_coordinator_once(&st_bg).await {
                tracing::warn!(error = %e, "node update coordinator pass failed");
            }
            let tick = st_bg.node_updates.timing().policy_tick;
            tokio::select! {
                () = st_bg.shutdown.cancelled() => return,
                () = rollout_wake.notified() => {}
                () = policy_wake.notified() => {}
                () = tokio::time::sleep(tick) => {}
            }
        }
    });
}
