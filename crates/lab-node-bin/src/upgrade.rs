//! Cryptographically verified self-upgrade and remote update staging for `lab-node` (§7.4 & §8.2).
//!
//! Security invariants:
//! - Fetches release binaries and `.minisig` files either from the authenticated controller mirror
//!   (`GET {controller}/api/node/releases/v{ver}/{filename}`, zero redirects, `.no_proxy()`) or
//!   from the **pinned official HTTPS release origin** (`SafeDnsResolver`, `.no_proxy()`, TLS 1.2+,
//!   `<= 3` allowlisted-host redirects, zero controller auth headers).
//! - Regardless of source, ALWAYS verifies `.minisig` Ed25519 signatures via [`minisign_verify`]
//!   streaming verification (`allow_legacy = false`) against [`EMBEDDED_RELEASE_PUBLIC_KEYS`].
//! - Verifies signed **trusted comment** metadata binding `version`, target `triple`, and asset
//!   `file` name to defeat replay/substitution attacks.
//! - Enforces [`semver::Version`] anti-downgrade monotonicity (strict `target > current` for remote
//!   updates; `target >= current` unless `--allow-downgrade` for local CLI upgrades).
//! - Streams downloads directly to `0600` (`O_CREAT | O_EXCL`) staging files on disk with on-the-fly
//!   SHA-256 + Minisign verification and hard byte caps (64 KiB `.minisig`, 256 MiB binary; zero
//!   256 MiB RAM buffers).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use futures_util::StreamExt as _;
use lab_node_proto::fsutil::{
    create_private_file, ensure_private_dir, open_regular_nofollow, probe_disk_space,
    sync_and_rename, sync_parent_dir,
};
#[cfg(target_os = "macos")]
use lab_node_proto::process::{BoundedCommandError, run_bounded_command};
use lab_ssrf::{SafeDnsResolver, is_forbidden_hostname, is_forbidden_ip};
use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::config::{UpdateSource, write_atomic_file};

/// Pinned official HTTPS release download origin for `lab-node upgrade`.
pub const OFFICIAL_RELEASE_ORIGIN: &str =
    "https://github.com/Isaac-Duarte/testlab/releases/download";

/// Allowlisted HTTPS hosts that `lab-node` may follow via `302` redirects when fetching release
/// binaries and `.minisig` files from GitHub Releases.
pub const RELEASE_ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

const RELEASE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const RELEASE_READ_TIMEOUT: Duration = Duration::from_secs(60);
const RELEASE_TOTAL_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_RELEASE_REDIRECTS: usize = 3;
/// Hard byte cap for downloaded `.minisig` signature files (64 KiB).
pub const MAX_RELEASE_SIG_BYTES: usize = 64 * 1024;
/// Hard byte cap for downloaded release binaries (256 MiB).
pub const MAX_RELEASE_BINARY_BYTES: usize = 256 * 1024 * 1024;
/// Minimum extra disk-space headroom required in `<data_dir>/updates/staging/` (32 MiB).
const MIN_STAGING_HEADROOM_BYTES: u64 = 32 * 1024 * 1024;
/// Minimum required free space when the server omits `Content-Length` (64 MiB).
const UNKNOWN_LENGTH_MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;
const RELEASE_USER_AGENT: &str = concat!("lab-node/", env!("CARGO_PKG_VERSION"));
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(400);
const STREAM_COPY_BUF_BYTES: usize = 64 * 1024;

/// Embedded Minisign Ed25519 release signing public keys (`minisign.pub` base64 lines).
///
/// Supports zero-downtime key rotation by verifying signatures against every embedded key.
/// Must remain in sync with `RELEASE_PUBLIC_KEYS` in `deploy/install-node.sh`.
pub const EMBEDDED_RELEASE_PUBLIC_KEYS: &[&str] =
    &["RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3"];

/// Current compiled `lab-node` semver string.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Persistent worker-local update state stored at `<data_dir>/updates/state.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateStateFile {
    /// Versions that previously failed or rolled back on this node; automated `StageUpdate`
    /// requests reject these until an operator explicitly passes `retry_failed: true`.
    #[serde(default)]
    pub failed_versions: Vec<String>,
}

/// Requested privileged applier action written to `<data_dir>/updates/apply.request`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyAction {
    /// Verify staged binary, back up `.lab-node.prev`, atomically swap, restart, and watch 60s.
    Apply,
    /// Post-watch commit after `ready.<nonce>`: delete `pending-verify.json` and `.lab-node.prev`.
    Commit,
    /// Post-watch rollback after `ready.<nonce>`: verify `pending-verify.json` and restore `.prev`.
    Rollback,
}

/// JSON request payload written by the unprivileged `lab-node` worker to `apply.request`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApplyRequest {
    pub action: ApplyAction,
    pub update_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Armed update verification record written by the applier to `<data_dir>/updates/pending-verify.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingVerify {
    pub update_id: Uuid,
    pub from_version: String,
    pub to_version: String,
    pub nonce: String,
    pub deadline_unix: i64,
}

/// Terminal outcome recorded in `<data_dir>/updates/last-result.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateResultOutcome {
    Succeeded,
    RolledBack,
    Failed,
}

/// Last update result persisted at `<data_dir>/updates/last-result.json` for boot reporting and
/// operator diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateLastResult {
    pub update_id: Uuid,
    pub outcome: UpdateResultOutcome,
    pub from_version: String,
    pub attempted_version: String,
    pub reason: String,
    pub timestamp_unix: i64,
    #[serde(default)]
    pub reported: bool,
}

/// Updates root directory (`<data_dir>/updates`).
pub fn updates_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("updates")
}

/// Private `0700` staging directory (`<data_dir>/updates/staging`).
pub fn staging_dir(data_dir: &Path) -> PathBuf {
    updates_dir(data_dir).join("staging")
}

/// Path to `<updates_dir>/state.json`.
pub fn state_file_path(updates_root: &Path) -> PathBuf {
    updates_root.join("state.json")
}

/// Path to `<updates_dir>/apply.request`.
pub fn apply_request_path(updates_root: &Path) -> PathBuf {
    updates_root.join("apply.request")
}

/// Path to `<updates_dir>/pending-verify.json`.
pub fn pending_verify_path(updates_root: &Path) -> PathBuf {
    updates_root.join("pending-verify.json")
}

/// Path to `<updates_dir>/last-result.json`.
pub fn last_result_path(updates_root: &Path) -> PathBuf {
    updates_root.join("last-result.json")
}

/// Path to `<updates_dir>/confirmed.<nonce>`.
pub fn confirmed_verdict_path(updates_root: &Path, nonce: &str) -> PathBuf {
    updates_root.join(format!("confirmed.{nonce}"))
}

/// Path to `<updates_dir>/ready.<nonce>`.
pub fn ready_verdict_path(updates_root: &Path, nonce: &str) -> PathBuf {
    updates_root.join(format!("ready.{nonce}"))
}

/// Path to `<updates_dir>/rollback.<nonce>`.
pub fn rollback_verdict_path(updates_root: &Path, nonce: &str) -> PathBuf {
    updates_root.join(format!("rollback.{nonce}"))
}

/// Sibling rollback backup path (`.lab-node.prev`) in the same directory as `target_binary`.
pub fn prev_binary_path(target_binary: &Path) -> PathBuf {
    target_binary
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(".lab-node.prev")
}

/// Load `<updates_root>/state.json`, returning an empty default when absent.
pub fn load_update_state(updates_root: &Path) -> anyhow::Result<UpdateStateFile> {
    let path = state_file_path(updates_root);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(UpdateStateFile::default()),
        Err(e) => return Err(e).with_context(|| format!("failed to stat {}", path.display())),
        Ok(_) => {}
    }
    let (file, _) =
        open_regular_nofollow(&path).map_err(|e| anyhow::anyhow!("state.json error: {e}"))?;
    let mut text = String::new();
    file.take(MAX_RELEASE_SIG_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if text.len() > MAX_RELEASE_SIG_BYTES {
        bail!("{} exceeds size limit", path.display());
    }
    serde_json::from_str(&text).with_context(|| format!("invalid JSON in {}", path.display()))
}

/// Atomically persist `<updates_root>/state.json` (mode `0644`).
pub fn save_update_state(updates_root: &Path, state: &UpdateStateFile) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(state)?;
    write_atomic_file(&state_file_path(updates_root), &json, 0o644)
}

/// Add `version` (normalized without leading `v`) to `<updates_root>/state.json` `failed_versions`.
pub fn record_failed_version(updates_root: &Path, version: &str) -> anyhow::Result<()> {
    let norm = version.trim().trim_start_matches('v').to_owned();
    let mut state = load_update_state(updates_root).unwrap_or_default();
    if !state.failed_versions.iter().any(|v| v == &norm) {
        state.failed_versions.push(norm);
    }
    save_update_state(updates_root, &state)
}

/// Remove `version` (normalized without leading `v`) from `failed_versions` if present.
pub fn clear_failed_version(updates_root: &Path, version: &str) -> anyhow::Result<bool> {
    let norm = version.trim().trim_start_matches('v');
    let mut state = load_update_state(updates_root)?;
    let before = state.failed_versions.len();
    state.failed_versions.retain(|v| v != norm);
    let removed = state.failed_versions.len() != before;
    if removed {
        save_update_state(updates_root, &state)?;
    }
    Ok(removed)
}

/// Load `<updates_root>/pending-verify.json` if present (using `O_NOFOLLOW`).
pub fn load_pending_verify(updates_root: &Path) -> anyhow::Result<Option<PendingVerify>> {
    let path = pending_verify_path(updates_root);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("failed to stat {}", path.display())),
        Ok(_) => {}
    }
    let (file, _) = open_regular_nofollow(&path)
        .map_err(|e| anyhow::anyhow!("pending-verify.json error: {e}"))?;
    let mut text = String::new();
    file.take(MAX_RELEASE_SIG_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if text.len() > MAX_RELEASE_SIG_BYTES {
        bail!("{} exceeds size limit", path.display());
    }
    let pending: PendingVerify = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    Ok(Some(pending))
}

/// Load `<updates_root>/last-result.json` if present (using `O_NOFOLLOW`).
pub fn load_last_result(updates_root: &Path) -> anyhow::Result<Option<UpdateLastResult>> {
    let path = last_result_path(updates_root);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("failed to stat {}", path.display())),
        Ok(_) => {}
    }
    let (file, _) =
        open_regular_nofollow(&path).map_err(|e| anyhow::anyhow!("last-result.json error: {e}"))?;
    let mut text = String::new();
    file.take(MAX_RELEASE_SIG_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if text.len() > MAX_RELEASE_SIG_BYTES {
        bail!("{} exceeds size limit", path.display());
    }
    let result: UpdateLastResult = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    Ok(Some(result))
}

/// Atomically write `<updates_root>/last-result.json` (mode `0644`).
pub fn save_last_result(updates_root: &Path, result: &UpdateLastResult) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(result)?;
    write_atomic_file(&last_result_path(updates_root), &json, 0o644)
}

/// Drop-unlink guard ensuring temporary staging files are removed on error or cancellation.
pub struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    /// Arm a guard that deletes `path` on drop unless [`Self::disarm`] is called.
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Disarm the guard after the temp file has been atomically promoted.
    pub fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Return the canonical release target triple for the running binary.
pub const fn host_target_triple() -> &'static str {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
    )))]
    {
        "unknown-target"
    }
}

/// Canonical release asset filename for `(version, target_triple)`.
pub fn release_asset_filename(version: &Version, target_triple: &str) -> String {
    format!("lab-node-v{version}-{target_triple}")
}

/// Construct pinned GitHub release binary and `.minisig` URLs for `(origin, version, target_triple)`.
pub fn release_asset_urls(
    origin: &str,
    version: &Version,
    target_triple: &str,
) -> anyhow::Result<(String, String, String)> {
    validate_release_origin(origin)?;
    let base = origin.trim_end_matches('/');
    let filename = release_asset_filename(version, target_triple);
    let bin_url = format!("{base}/v{version}/{filename}");
    let sig_url = format!("{bin_url}.minisig");
    Ok((filename, bin_url, sig_url))
}

/// Construct controller-hosted release binary and `.minisig` URLs
/// (`GET {controller_base}/api/node/releases/v{version}/{filename}`).
pub fn controller_release_asset_urls(
    controller_http_base: &str,
    version: &Version,
    target_triple: &str,
) -> (String, String, String) {
    let base = controller_http_base.trim_end_matches('/');
    let filename = release_asset_filename(version, target_triple);
    let bin_url = format!("{base}/api/node/releases/v{version}/{filename}");
    let sig_url = format!("{bin_url}.minisig");
    (filename, bin_url, sig_url)
}

/// Verify that `origin` is a valid HTTPS release origin (no credentials, query, or fragment).
pub fn validate_release_origin(origin: &str) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(origin.trim())
        .with_context(|| format!("invalid release origin {origin:?}"))?;
    if parsed.scheme() != "https" {
        bail!(
            "release origin must use https://, got {:?}",
            parsed.scheme()
        );
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        bail!("release origin must not contain credentials, query parameters, or fragments");
    }
    if parsed.host_str().is_none() {
        bail!("release origin is missing a host");
    }
    Ok(())
}

/// Check semver anti-downgrade monotonicity (`target >= current` unless `allow_downgrade`).
pub fn check_version_monotonicity(
    current: &Version,
    target: &Version,
    allow_downgrade: bool,
) -> anyhow::Result<()> {
    if target < current && !allow_downgrade {
        bail!(
            "refusing downgrade from v{current} to v{target} (pass --allow-downgrade to override)"
        );
    }
    Ok(())
}

/// Enforce strict remote update version monotonicity (`target > current`).
pub fn check_remote_version_upgrade(current: &Version, target: &Version) -> anyhow::Result<()> {
    if target < current {
        bail!("refusing remote downgrade from v{current} to v{target}");
    }
    if target == current {
        bail!("target version v{target} is already installed");
    }
    Ok(())
}

/// Parse key-value metadata fields (`key:value` separated by tabs or whitespace) from a Minisign
/// trusted comment.
pub fn parse_trusted_comment(trusted_comment: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for token in trusted_comment.split(['\t', ' ']) {
        let token = token.trim();
        if let Some((k, v)) = token.split_once(':')
            && !k.is_empty()
            && !v.is_empty()
        {
            map.insert(k.to_owned(), v.to_owned());
        }
    }
    map
}

/// Validate that a decoded Minisign signature's trusted comment binds `(version, target, file)`.
pub fn validate_trusted_comment(
    signature: &Signature,
    target_version: &Version,
    expected_triple: &str,
    expected_filename: &str,
) -> anyhow::Result<()> {
    let meta = parse_trusted_comment(signature.trusted_comment());
    let expected_ver = target_version.to_string();
    match meta.get("version").map(String::as_str) {
        Some(v) if v.trim_start_matches('v') == expected_ver => {}
        other => bail!(
            "signed trusted comment version mismatch: expected {expected_ver:?}, got {other:?}"
        ),
    }
    match meta.get("target").map(String::as_str) {
        Some(t) if t == expected_triple => {}
        other => bail!(
            "signed trusted comment target mismatch: expected {expected_triple:?}, got {other:?}"
        ),
    }
    match meta.get("file").map(String::as_str) {
        Some(f) if f == expected_filename => {}
        other => bail!(
            "signed trusted comment filename mismatch: expected {expected_filename:?}, got {other:?}"
        ),
    }
    Ok(())
}

/// Verify that `header` begins with the expected native executable magic for `target_triple`
/// (ELF on Linux, 64-bit or universal Mach-O on macOS).
pub fn verify_binary_magic(header: &[u8], target_triple: &str) -> anyhow::Result<()> {
    if header.len() < 4 {
        bail!(
            "release binary is too small ({} bytes) to contain a valid executable header",
            header.len()
        );
    }
    let magic = [header[0], header[1], header[2], header[3]];
    if target_triple.contains("linux") {
        if magic != [0x7f, b'E', b'L', b'F'] {
            bail!(
                "release binary for {target_triple} does not have an ELF header (got {magic:02x?})"
            );
        }
    } else if target_triple.contains("darwin") {
        let valid_macho = matches!(
            magic,
            [0xcf, 0xfa, 0xed, 0xfe] // MH_MAGIC_64 (little-endian)
                | [0xfe, 0xed, 0xfa, 0xcf] // MH_CIGAM_64
                | [0xca, 0xfe, 0xba, 0xbe | 0xbf] // FAT_MAGIC / FAT_MAGIC_64
                | [0xbe | 0xbf, 0xba, 0xfe, 0xca] // FAT_CIGAM / FAT_CIGAM_64
        );
        if !valid_macho {
            bail!(
                "release binary for {target_triple} does not have a valid Mach-O header (got {magic:02x?})"
            );
        }
    }
    Ok(())
}

/// On macOS, verify the Mach-O code signature (`codesign -v --strict`) before swapping.
/// No-op on non-macOS targets.
pub async fn verify_macos_codesign(binary_path: &Path) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let path_str = binary_path.to_string_lossy().into_owned();
        let out = run_bounded_command(
            "codesign",
            &["-v", "--strict", &path_str],
            None,
            MAX_RELEASE_SIG_BYTES,
            MAX_RELEASE_SIG_BYTES,
            Duration::from_secs(15),
        )
        .await
        .map_err(|e| match e {
            BoundedCommandError::Timeout(d) => {
                anyhow::anyhow!("`codesign -v --strict` timed out after {}s", d.as_secs())
            }
            BoundedCommandError::Spawn(err) | BoundedCommandError::Io(err) => {
                anyhow::anyhow!("failed to run `codesign -v --strict`: {err}")
            }
        })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "macOS codesign verification failed for {}: {}",
                binary_path.display(),
                stderr.trim()
            );
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = binary_path;
        Ok(())
    }
}

/// Decode all embedded Minisign public keys and initialize matching [`minisign_verify::StreamVerifier`]s
/// (`allow_legacy = false` is enforced unconditionally by `PublicKey::verify_stream`).
fn decode_public_keys(public_keys_b64: &[&str]) -> anyhow::Result<Vec<PublicKey>> {
    if public_keys_b64.is_empty() {
        bail!("no embedded release public keys configured");
    }
    let mut keys = Vec::with_capacity(public_keys_b64.len());
    for raw in public_keys_b64 {
        let pk = PublicKey::from_base64(raw)
            .map_err(|e| anyhow::anyhow!("invalid embedded minisign public key: {e}"))?;
        keys.push(pk);
    }
    Ok(keys)
}

/// Verify an in-memory release binary against a slice of Minisign public keys (`allow_legacy = false`),
/// signed trusted comment bindings (`version`, `target`, `file`), and `semver` monotonicity.
#[expect(
    clippy::too_many_arguments,
    reason = "signature verification keeps keys, signature text, payload, expected metadata bindings, and current version explicit"
)]
pub fn verify_signed_release_with_keys(
    public_keys_b64: &[&str],
    current_version: &Version,
    target_version: &Version,
    expected_triple: &str,
    expected_filename: &str,
    allow_downgrade: bool,
    binary_bytes: &[u8],
    minisig_text: &str,
) -> anyhow::Result<()> {
    check_version_monotonicity(current_version, target_version, allow_downgrade)?;
    let keys = decode_public_keys(public_keys_b64)?;
    let signature = Signature::decode(minisig_text)
        .map_err(|e| anyhow::anyhow!("invalid .minisig signature encoding: {e}"))?;

    let mut last_err = None;
    let mut verified = false;
    for pk in &keys {
        match pk.verify(binary_bytes, &signature, false) {
            Ok(()) => {
                verified = true;
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    if !verified {
        bail!(
            "minisign signature verification failed against all {} embedded key(s): {}",
            keys.len(),
            last_err.map_or_else(|| "no matching key".into(), |e| e.to_string())
        );
    }

    validate_trusted_comment(
        &signature,
        target_version,
        expected_triple,
        expected_filename,
    )?;
    Ok(())
}

/// Verify an in-memory release binary against a single Minisign public key (`allow_legacy = false`).
#[expect(
    clippy::too_many_arguments,
    reason = "preserves explicit single-key signature verification parameters"
)]
pub fn verify_signed_release(
    public_key_b64: &str,
    current_version: &Version,
    target_version: &Version,
    expected_triple: &str,
    expected_filename: &str,
    allow_downgrade: bool,
    binary_bytes: &[u8],
    minisig_text: &str,
) -> anyhow::Result<()> {
    verify_signed_release_with_keys(
        &[public_key_b64],
        current_version,
        target_version,
        expected_triple,
        expected_filename,
        allow_downgrade,
        binary_bytes,
        minisig_text,
    )
}

/// Stream bytes from `reader` (optionally copying to `writer`) in 64 KiB chunks while verifying
/// Minisign pre-hashed Ed25519 signature (`allow_legacy = false`), trusted comment bindings,
/// binary magic header, hard size cap (`max_bytes`), and computing lowercase hex SHA-256.
#[expect(
    clippy::too_many_arguments,
    reason = "streaming verifier keeps I/O streams, caps, keys, and expected metadata explicit"
)]
pub fn stream_verify_and_copy<R: Read, W: Write>(
    mut reader: R,
    mut writer: Option<&mut W>,
    max_bytes: usize,
    public_keys_b64: &[&str],
    target_version: &Version,
    expected_triple: &str,
    expected_filename: &str,
    minisig_text: &str,
    check_magic: bool,
) -> anyhow::Result<(String, u64)> {
    let keys = decode_public_keys(public_keys_b64)?;
    let signature = Signature::decode(minisig_text)
        .map_err(|e| anyhow::anyhow!("invalid .minisig signature encoding: {e}"))?;
    validate_trusted_comment(
        &signature,
        target_version,
        expected_triple,
        expected_filename,
    )?;

    let mut verifiers = Vec::new();
    let mut init_err = None;
    for pk in &keys {
        match pk.verify_stream(&signature) {
            Ok(v) => verifiers.push(v),
            Err(e) => init_err = Some(e),
        }
    }
    if verifiers.is_empty() {
        bail!(
            "no embedded release key accepts .minisig signature: {}",
            init_err.map_or_else(|| "no matching key ID".into(), |e| e.to_string())
        );
    }

    let mut hasher = Sha256::new();
    let mut header = Vec::with_capacity(64);
    let mut buf = vec![0u8; STREAM_COPY_BUF_BYTES];
    let mut total: usize = 0;

    loop {
        let n = reader
            .read(&mut buf)
            .context("failed reading release binary stream")?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        total = total.saturating_add(n);
        if total > max_bytes {
            bail!("release binary exceeds maximum allowed size ({max_bytes} bytes)");
        }
        if header.len() < 64 {
            let take = (64 - header.len()).min(chunk.len());
            header.extend_from_slice(&chunk[..take]);
        }
        hasher.update(chunk);
        for v in &mut verifiers {
            v.update(chunk);
        }
        if let Some(w) = writer.as_deref_mut() {
            w.write_all(chunk)
                .context("failed writing release binary copy")?;
        }
    }

    if total == 0 {
        bail!("refusing empty release binary");
    }
    if check_magic {
        verify_binary_magic(&header, expected_triple)?;
    }

    let mut last_err = None;
    let mut verified = false;
    for mut v in verifiers {
        match v.finalize() {
            Ok(()) => {
                verified = true;
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    if !verified {
        bail!(
            "minisign signature verification failed: {}",
            last_err.map_or_else(|| "invalid signature".into(), |e| e.to_string())
        );
    }

    Ok((hex::encode(hasher.finalize()), total as u64))
}

/// Check that `available_bytes` satisfies disk-space preflight requirements for staging a release
/// binary of `content_length` bytes.
pub fn check_staging_disk_space(
    available_bytes: u64,
    content_length: Option<u64>,
) -> anyhow::Result<()> {
    let required = match content_length {
        Some(cl) => cl.saturating_add(MIN_STAGING_HEADROOM_BYTES),
        None => UNKNOWN_LENGTH_MIN_FREE_BYTES,
    };
    if available_bytes < required {
        bail!(
            "insufficient disk space in updates staging directory: {} MiB free, need at least {} MiB",
            available_bytes / (1024 * 1024),
            required.div_ceil(1024 * 1024)
        );
    }
    Ok(())
}

/// Atomically replace `dest_binary` with `new_binary` via same-directory temp file + `chmod 0755`
/// + `fsync` + `rename`.
pub fn atomic_replace_binary(dest_binary: &Path, new_binary: &[u8]) -> anyhow::Result<()> {
    if new_binary.is_empty() {
        bail!("refusing to install empty binary");
    }
    write_atomic_file(dest_binary, new_binary, 0o755)
}

/// Validate a release download / redirect target URL against `allowed_hosts`, HTTPS-only scheme
/// (unless `allow_private` is enabled in unit tests), absence of embedded credentials, and SSRF
/// host/IP guards.
pub fn validate_release_redirect_url(
    url: &reqwest::Url,
    allowed_hosts: &[String],
    allow_private: bool,
) -> anyhow::Result<()> {
    let scheme_ok = if allow_private {
        matches!(url.scheme(), "https" | "http")
    } else {
        url.scheme() == "https"
    };
    if !scheme_ok {
        bail!("release redirect must use https://, got {:?}", url.scheme());
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("release redirect URL must not contain embedded credentials");
    }
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow::anyhow!("release redirect URL is missing a host"))?;
    let norm_host = host.trim_end_matches('.');
    if !allowed_hosts
        .iter()
        .any(|allowed| norm_host.eq_ignore_ascii_case(allowed.trim_end_matches('.')))
    {
        bail!("release redirect target host {host:?} is not in allowlist");
    }
    if !allow_private {
        if is_forbidden_hostname(norm_host) {
            bail!("release redirect target host {host:?} is forbidden");
        }
        let bare = norm_host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = bare.parse::<IpAddr>()
            && is_forbidden_ip(ip)
        {
            bail!("release redirect target IP {ip} is not allowed");
        }
    }
    Ok(())
}

/// Load optional custom PEM CA certificates into a `reqwest::ClientBuilder`.
fn apply_ca_cert(
    mut builder: reqwest::ClientBuilder,
    ca_cert: Option<&Path>,
) -> anyhow::Result<reqwest::ClientBuilder> {
    if let Some(path) = ca_cert {
        let pem = std::fs::read(path)
            .with_context(|| format!("failed to read CA certificate {}", path.display()))?;
        let certs = reqwest::Certificate::from_pem_bundle(&pem)
            .with_context(|| format!("failed to parse PEM certificates in {}", path.display()))?;
        if certs.is_empty() {
            bail!("no certificates found in {}", path.display());
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder)
}

/// Build the dedicated unauthenticated HTTP client for fetching GitHub Releases.
///
/// Enforces `.no_proxy()`, [`SafeDnsResolver`], TLS 1.2+, HTTPS-only, explicit connect/read/total
/// timeouts, zero controller auth headers, and a strict allowlisted-host redirect policy
/// (`<= 3` hops across [`RELEASE_ALLOWED_HOSTS`]).
pub fn build_release_client(ca_cert: Option<&Path>) -> anyhow::Result<reqwest::Client> {
    let allowed: Vec<String> = RELEASE_ALLOWED_HOSTS
        .iter()
        .map(|h| (*h).to_owned())
        .collect();
    build_release_client_with_policy(ca_cert, allowed, false)
}

/// Build the authenticated controller HTTP client for controller-hosted releases
/// (`GET {controller}/api/node/releases/v{ver}/{filename}`).
///
/// Enforces `redirect::Policy::none()`, `.no_proxy()`, explicit connect/read/total timeouts, and
/// optional `--ca-cert` so Bearer tokens and Cloudflare Service Tokens never leak on redirects.
pub fn build_controller_release_client(ca_cert: Option<&Path>) -> anyhow::Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(RELEASE_CONNECT_TIMEOUT)
        .read_timeout(RELEASE_READ_TIMEOUT)
        .timeout(RELEASE_TOTAL_TIMEOUT)
        .user_agent(RELEASE_USER_AGENT);
    let builder = apply_ca_cert(builder, ca_cert)?;
    builder
        .build()
        .context("failed to build controller release HTTP client")
}

fn build_release_client_with_policy(
    ca_cert: Option<&Path>,
    allowed_hosts: Vec<String>,
    allow_private: bool,
) -> anyhow::Result<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_RELEASE_REDIRECTS {
            return attempt.error("too many release redirects");
        }
        if let Err(err) =
            validate_release_redirect_url(attempt.url(), &allowed_hosts, allow_private)
        {
            return attempt.error(err.to_string());
        }
        attempt.follow()
    });

    let mut builder = reqwest::Client::builder()
        .redirect(policy)
        .no_proxy()
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .connect_timeout(RELEASE_CONNECT_TIMEOUT)
        .read_timeout(RELEASE_READ_TIMEOUT)
        .timeout(RELEASE_TOTAL_TIMEOUT)
        .user_agent(RELEASE_USER_AGENT);

    if !allow_private {
        builder = builder
            .https_only(true)
            .dns_resolver(Arc::new(SafeDnsResolver));
    }

    let builder = apply_ca_cert(builder, ca_cert)?;

    builder
        .build()
        .context("failed to build release download HTTP client")
}

async fn read_capped_body(
    resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
    cancel: &CancellationToken,
) -> anyhow::Result<Vec<u8>> {
    if let Some(cl) = resp.content_length()
        && cl > max_bytes as u64
    {
        bail!("{label} exceeds maximum allowed size ({max_bytes} bytes)");
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            () = cancel.cancelled() => bail!("{label} download cancelled"),
            item = stream.next() => item,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.with_context(|| format!("failed streaming {label} response body"))?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            bail!("{label} exceeds maximum allowed size ({max_bytes} bytes)");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Optional progress/log sink invoked during [`stage_release_update`].
#[derive(Clone, Default)]
pub struct StageProgressSink {
    rpc: Option<lab_node_proto::RpcContext>,
}

impl StageProgressSink {
    /// Wrap an active [`lab_node_proto::RpcContext`] to stream `RpcLog` and `RpcProgress`.
    pub fn from_rpc(ctx: lab_node_proto::RpcContext) -> Self {
        Self { rpc: Some(ctx) }
    }

    async fn log(&self, msg: impl Into<String>) {
        if let Some(rpc) = &self.rpc {
            rpc.log(msg).await;
        }
    }

    async fn progress(&self, p: f32) {
        if let Some(rpc) = &self.rpc {
            rpc.progress(p).await;
        }
    }
}

/// Parameters controlling [`stage_release_update`].
pub struct StageReleaseParams<'a> {
    pub update_source: UpdateSource,
    pub controller_http_base: Option<&'a str>,
    pub node_token: Option<&'a Zeroizing<String>>,
    pub cf_service_token: Option<&'a (String, Zeroizing<String>)>,
    pub ca_cert: Option<&'a Path>,
    pub data_dir: &'a Path,
    pub current_version: &'a Version,
    pub target_version: &'a Version,
    pub target_triple: &'a str,
    pub public_keys: &'a [&'a str],
    pub github_origin: &'a str,
    pub allow_private_github: bool,
    pub allow_downgrade: bool,
    pub check_magic: bool,
    pub enforce_codesign: bool,
}

/// Result of a verified staged release download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedReleaseResult {
    pub filename: String,
    pub staged_binary_path: PathBuf,
    pub staged_sig_path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    pub fetched_from: UpdateSource,
}

fn attach_controller_auth(
    mut req: reqwest::RequestBuilder,
    token: Option<&Zeroizing<String>>,
    cf_token: Option<&(String, Zeroizing<String>)>,
) -> reqwest::RequestBuilder {
    if let Some(tok) = token {
        req = req.bearer_auth(tok.as_str());
    }
    if let Some((cid, csec)) = cf_token {
        req = req
            .header("CF-Access-Client-Id", cid)
            .header("CF-Access-Client-Secret", csec.as_str());
    }
    req
}

async fn send_cancellable(
    req: reqwest::RequestBuilder,
    cancel: &CancellationToken,
    label: &str,
) -> anyhow::Result<reqwest::Response> {
    tokio::select! {
        () = cancel.cancelled() => bail!("{label} cancelled"),
        res = req.send() => res.with_context(|| format!("failed fetching {label}")),
    }
}

/// Download a release `.minisig` + binary according to `params.update_source`, streaming directly
/// into a `0600` temp file (`O_CREAT | O_EXCL`) inside `<data_dir>/updates/staging/` (`0700`)
/// while verifying Minisign (`allow_legacy = false`), trusted comment bindings, SHA-256, and
/// ELF/Mach-O (+ macOS `codesign -v`).
pub async fn stage_release_update(
    params: &StageReleaseParams<'_>,
    sink: &StageProgressSink,
    cancel: &CancellationToken,
) -> anyhow::Result<StagedReleaseResult> {
    if params.allow_downgrade {
        check_version_monotonicity(params.current_version, params.target_version, true)?;
    } else {
        check_remote_version_upgrade(params.current_version, params.target_version)?;
    }

    let keys = decode_public_keys(params.public_keys)?;
    let filename = release_asset_filename(params.target_version, params.target_triple);
    let stage_dir = staging_dir(params.data_dir);
    ensure_private_dir(&stage_dir)
        .await
        .map_err(|e| anyhow::anyhow!("failed to prepare staging directory: {e}"))?;

    // Resolve source and fetch `.minisig` + binary response streams.
    let (fetched_from, minisig_text, bin_resp) =
        fetch_release_responses(params, &filename, sink, cancel).await?;

    // Validate `.minisig` structure and signed trusted comment bindings BEFORE writing the binary.
    let signature = Signature::decode(&minisig_text)
        .map_err(|e| anyhow::anyhow!("invalid .minisig signature encoding: {e}"))?;
    validate_trusted_comment(
        &signature,
        params.target_version,
        params.target_triple,
        &filename,
    )?;

    let mut verifiers = Vec::new();
    let mut init_err = None;
    for pk in &keys {
        match pk.verify_stream(&signature) {
            Ok(v) => verifiers.push(v),
            Err(e) => init_err = Some(e),
        }
    }
    if verifiers.is_empty() {
        bail!(
            "no embedded release key accepts .minisig signature: {}",
            init_err.map_or_else(|| "no matching key ID".into(), |e| e.to_string())
        );
    }

    // Disk-space preflight BEFORE streaming bytes to disk.
    let content_length = bin_resp.content_length();
    if let Some(cl) = content_length
        && cl > MAX_RELEASE_BINARY_BYTES as u64
    {
        bail!("release binary exceeds maximum allowed size ({MAX_RELEASE_BINARY_BYTES} bytes)");
    }
    let stage_dir_probe = stage_dir.clone();
    let space = tokio::task::spawn_blocking(move || probe_disk_space(&stage_dir_probe))
        .await
        .context("disk space probe task panicked")?
        .with_context(|| format!("failed to probe disk space in {}", stage_dir.display()))?;
    check_staging_disk_space(space.available_bytes, content_length)?;

    // Create private `0600` O_CREAT|O_EXCL temp file with drop-unlink cleanup.
    let tmp_bin_path = stage_dir.join(format!(".{filename}.{}.tmp", Uuid::new_v4().simple()));
    let mut tmp_guard = TempFileGuard::new(tmp_bin_path.clone());
    let mut tmp_file = create_private_file(&tmp_bin_path)
        .await
        .map_err(|e| anyhow::anyhow!("failed to create staging temp file: {e}"))?;

    sink.log(format!(
        "Downloading {filename} from {}...",
        match fetched_from {
            UpdateSource::Controller => "controller release mirror",
            UpdateSource::Github | UpdateSource::Auto => "pinned GitHub Releases",
        }
    ))
    .await;

    let mut hasher = Sha256::new();
    let mut header = Vec::with_capacity(64);
    let mut written: usize = 0;
    let mut last_progress = Instant::now();
    let mut stream = bin_resp.bytes_stream();

    loop {
        let next = tokio::select! {
            () = cancel.cancelled() => bail!("release binary download cancelled"),
            item = stream.next() => item,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.context("failed streaming release binary")?;
        written = written.saturating_add(chunk.len());
        if written > MAX_RELEASE_BINARY_BYTES {
            bail!("release binary exceeds maximum allowed size ({MAX_RELEASE_BINARY_BYTES} bytes)");
        }
        if header.len() < 64 {
            let take = (64 - header.len()).min(chunk.len());
            header.extend_from_slice(&chunk[..take]);
        }
        hasher.update(&chunk);
        for v in &mut verifiers {
            v.update(&chunk);
        }
        tmp_file
            .write_all(&chunk)
            .await
            .context("failed writing release binary to staging file")?;

        if let Some(total) = content_length
            && total > 0
            && last_progress.elapsed() >= PROGRESS_EMIT_INTERVAL
        {
            let frac = (written as f32 / total as f32).clamp(0.0, 0.95);
            sink.progress(frac).await;
            last_progress = Instant::now();
        }
    }

    if written == 0 {
        bail!("downloaded release binary is empty");
    }
    tmp_file
        .sync_all()
        .await
        .context("failed to fsync staged release binary")?;
    drop(tmp_file);

    // Cryptographic signature & binary format checks.
    if params.check_magic {
        verify_binary_magic(&header, params.target_triple)?;
    }
    let mut last_err = None;
    let mut verified = false;
    for mut v in verifiers {
        match v.finalize() {
            Ok(()) => {
                verified = true;
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    if !verified {
        bail!(
            "minisign signature verification failed: {}",
            last_err.map_or_else(|| "invalid signature".into(), |e| e.to_string())
        );
    }

    if params.enforce_codesign {
        verify_macos_codesign(&tmp_bin_path).await?;
    }

    let sha256 = hex::encode(hasher.finalize());
    sink.log(format!(
        "Verified Minisign Ed25519 signature and SHA-256 ({sha256}) for {filename}"
    ))
    .await;

    // Atomically promote staged binary + `.minisig` into `<staging_dir>/<filename>[.minisig]` (`0600`).
    let final_bin_path = stage_dir.join(&filename);
    let final_sig_path = stage_dir.join(format!("{filename}.minisig"));
    let bin_src = tmp_bin_path.clone();
    let bin_dst = final_bin_path.clone();
    let sig_dst = final_sig_path.clone();
    let sig_bytes = minisig_text.into_bytes();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        write_atomic_file(&sig_dst, &sig_bytes, 0o600)?;
        sync_and_rename(&bin_src, &bin_dst)
            .map_err(|e| anyhow::anyhow!("failed to promote staged binary: {e}"))?;
        Ok(())
    })
    .await
    .context("staging promote task panicked")??;
    tmp_guard.disarm();
    sink.progress(1.0).await;

    Ok(StagedReleaseResult {
        filename,
        staged_binary_path: final_bin_path,
        staged_sig_path: final_sig_path,
        sha256,
        bytes: written as u64,
        fetched_from,
    })
}

async fn fetch_release_responses(
    params: &StageReleaseParams<'_>,
    filename: &str,
    sink: &StageProgressSink,
    cancel: &CancellationToken,
) -> anyhow::Result<(UpdateSource, String, reqwest::Response)> {
    // 1. Controller-first for `Controller` and `Auto`.
    if matches!(
        params.update_source,
        UpdateSource::Controller | UpdateSource::Auto
    ) {
        let base = params.controller_http_base.ok_or_else(|| {
            anyhow::anyhow!("controller base URL is required for controller release fetching")
        })?;
        let (_, bin_url, sig_url) =
            controller_release_asset_urls(base, params.target_version, params.target_triple);
        let ctrl_client = build_controller_release_client(params.ca_cert)?;
        sink.log(format!("Checking controller release mirror for {filename}"))
            .await;

        let sig_req = attach_controller_auth(
            ctrl_client.get(&sig_url),
            params.node_token,
            params.cf_service_token,
        );
        let sig_resp = send_cancellable(sig_req, cancel, &sig_url).await?;
        if sig_resp.status() == reqwest::StatusCode::NOT_FOUND {
            if params.update_source == UpdateSource::Controller {
                bail!(
                    "controller does not host release signature for v{} ({}) (HTTP 404)",
                    params.target_version,
                    params.target_triple
                );
            }
            sink.log(format!(
                "Controller has no hosted release for {filename} (HTTP 404); falling back to pinned GitHub Releases"
            ))
            .await;
        } else if !sig_resp.status().is_success() {
            bail!(
                "controller release signature download failed: HTTP {}",
                sig_resp.status()
            );
        } else {
            let sig_bytes =
                read_capped_body(sig_resp, MAX_RELEASE_SIG_BYTES, ".minisig", cancel).await?;
            let minisig_text = String::from_utf8(sig_bytes)
                .context("controller release .minisig body is not valid UTF-8")?;

            let bin_req = attach_controller_auth(
                ctrl_client.get(&bin_url),
                params.node_token,
                params.cf_service_token,
            );
            let bin_resp = send_cancellable(bin_req, cancel, &bin_url).await?;
            if bin_resp.status() == reqwest::StatusCode::NOT_FOUND
                && params.update_source == UpdateSource::Auto
            {
                sink.log(format!(
                    "Controller has no hosted binary for {filename} (HTTP 404); falling back to pinned GitHub Releases"
                ))
                .await;
            } else if !bin_resp.status().is_success() {
                bail!(
                    "controller release binary download failed: HTTP {}",
                    bin_resp.status()
                );
            } else {
                return Ok((UpdateSource::Controller, minisig_text, bin_resp));
            }
        }
    }

    // 2. Pinned GitHub Releases (or fallback in `Auto` mode).
    let (_, bin_url, sig_url) = if params.allow_private_github {
        let base = params.github_origin.trim_end_matches('/');
        let b = format!("{base}/v{}/{filename}", params.target_version);
        let s = format!("{b}.minisig");
        (filename.to_owned(), b, s)
    } else {
        release_asset_urls(
            params.github_origin,
            params.target_version,
            params.target_triple,
        )?
    };
    let gh_client = if params.allow_private_github {
        let parsed = reqwest::Url::parse(params.github_origin)
            .with_context(|| format!("invalid test github origin {:?}", params.github_origin))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("missing host in test github origin"))?
            .to_owned();
        build_release_client_with_policy(params.ca_cert, vec![host], true)?
    } else {
        build_release_client(params.ca_cert)?
    };

    let sig_resp = send_cancellable(gh_client.get(&sig_url), cancel, &sig_url).await?;
    if !sig_resp.status().is_success() {
        bail!(
            "release signature download failed: HTTP {}",
            sig_resp.status()
        );
    }
    let sig_bytes = read_capped_body(sig_resp, MAX_RELEASE_SIG_BYTES, ".minisig", cancel).await?;
    let minisig_text =
        String::from_utf8(sig_bytes).context("release .minisig body is not valid UTF-8")?;

    let bin_resp = send_cancellable(gh_client.get(&bin_url), cancel, &bin_url).await?;
    if !bin_resp.status().is_success() {
        bail!("release binary download failed: HTTP {}", bin_resp.status());
    }
    Ok((UpdateSource::Github, minisig_text, bin_resp))
}

/// Execute `lab-node upgrade`: stream binary + `.minisig` from the pinned official release origin
/// to a sibling temp file, verify signature + trusted comment + semver monotonicity + binary magic
/// (+ macOS `codesign -v`), and atomically swap.
pub async fn run_upgrade(
    target_version_str: &str,
    allow_downgrade: bool,
    dry_run: bool,
    ca_cert: Option<&Path>,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let current = Version::parse(CURRENT_VERSION)
        .with_context(|| format!("invalid current semver {CURRENT_VERSION:?}"))?;
    let target = Version::parse(target_version_str.trim().trim_start_matches('v'))
        .with_context(|| format!("invalid target semver {target_version_str:?}"))?;
    check_version_monotonicity(&current, &target, allow_downgrade)?;

    let triple = host_target_triple();
    let (filename, bin_url, sig_url) =
        release_asset_urls(OFFICIAL_RELEASE_ORIGIN, &target, triple)?;

    if dry_run {
        writeln!(out, "Current version: v{current}")?;
        writeln!(out, "Target version:  v{target} ({triple})")?;
        writeln!(out, "Binary URL:      {bin_url}")?;
        writeln!(out, "Signature URL:   {sig_url}")?;
        return Ok(());
    }

    let exe_path =
        std::env::current_exe().context("failed to determine current executable path")?;
    let exe_dir = exe_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let cancel = CancellationToken::new();
    let client = build_release_client(ca_cert)?;
    let sig_resp = send_cancellable(client.get(&sig_url), &cancel, &sig_url).await?;
    if !sig_resp.status().is_success() {
        bail!(
            "release signature download failed: HTTP {}",
            sig_resp.status()
        );
    }
    let sig_bytes = read_capped_body(sig_resp, MAX_RELEASE_SIG_BYTES, ".minisig", &cancel).await?;
    let minisig_text =
        String::from_utf8(sig_bytes).context("release .minisig body is not valid UTF-8")?;

    let keys = decode_public_keys(EMBEDDED_RELEASE_PUBLIC_KEYS)?;
    let signature = Signature::decode(&minisig_text)
        .map_err(|e| anyhow::anyhow!("invalid .minisig signature encoding: {e}"))?;
    validate_trusted_comment(&signature, &target, triple, &filename)?;

    let mut verifiers = Vec::new();
    let mut init_err = None;
    for pk in &keys {
        match pk.verify_stream(&signature) {
            Ok(v) => verifiers.push(v),
            Err(e) => init_err = Some(e),
        }
    }
    if verifiers.is_empty() {
        bail!(
            "no embedded release key accepts .minisig signature: {}",
            init_err.map_or_else(|| "no matching key ID".into(), |e| e.to_string())
        );
    }

    let bin_resp = send_cancellable(client.get(&bin_url), &cancel, &bin_url).await?;
    if !bin_resp.status().is_success() {
        bail!("release binary download failed: HTTP {}", bin_resp.status());
    }
    let content_length = bin_resp.content_length();
    if let Some(cl) = content_length
        && cl > MAX_RELEASE_BINARY_BYTES as u64
    {
        bail!("release binary exceeds maximum allowed size ({MAX_RELEASE_BINARY_BYTES} bytes)");
    }
    let dir_probe = exe_dir.to_path_buf();
    let space = tokio::task::spawn_blocking(move || probe_disk_space(&dir_probe))
        .await
        .context("disk space probe task panicked")?
        .with_context(|| format!("failed to probe disk space in {}", exe_dir.display()))?;
    check_staging_disk_space(space.available_bytes, content_length)?;

    let tmp_path = exe_dir.join(format!(".lab-node-upgrade-{}.tmp", Uuid::new_v4().simple()));
    let mut guard = TempFileGuard::new(tmp_path.clone());
    let mut tmp_file = create_private_file(&tmp_path)
        .await
        .map_err(|e| anyhow::anyhow!("failed to create upgrade temp file: {e}"))?;

    let mut header = Vec::with_capacity(64);
    let mut written: usize = 0;
    let mut stream = bin_resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("failed streaming release binary")?;
        written = written.saturating_add(chunk.len());
        if written > MAX_RELEASE_BINARY_BYTES {
            bail!("release binary exceeds maximum allowed size ({MAX_RELEASE_BINARY_BYTES} bytes)");
        }
        if header.len() < 64 {
            let take = (64 - header.len()).min(chunk.len());
            header.extend_from_slice(&chunk[..take]);
        }
        for v in &mut verifiers {
            v.update(&chunk);
        }
        tmp_file
            .write_all(&chunk)
            .await
            .context("failed writing release binary")?;
    }
    if written == 0 {
        bail!("refusing to install empty binary");
    }
    tmp_file.sync_all().await?;
    drop(tmp_file);

    verify_binary_magic(&header, triple)?;
    let mut last_err = None;
    let mut verified = false;
    for mut v in verifiers {
        match v.finalize() {
            Ok(()) => {
                verified = true;
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    if !verified {
        bail!(
            "minisign signature verification failed: {}",
            last_err.map_or_else(|| "invalid signature".into(), |e| e.to_string())
        );
    }

    if cfg!(target_os = "macos") {
        verify_macos_codesign(&tmp_path).await?;
    }

    let swap_src = tmp_path.clone();
    let swap_dst = exe_path.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        lab_node_proto::fsutil::set_unix_mode(&swap_src, 0o755)
            .map_err(|e| anyhow::anyhow!("failed to chmod upgraded binary: {e}"))?;
        sync_and_rename(&swap_src, &swap_dst)
            .map_err(|e| anyhow::anyhow!("failed to swap upgraded binary: {e}"))?;
        sync_parent_dir(&swap_dst);
        Ok(())
    })
    .await
    .context("binary swap task panicked")??;
    guard.disarm();

    writeln!(
        out,
        "Verified minisign signature and upgraded {} to v{target}. Restart the lab-node service to activate.",
        exe_path.display()
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64;

    // Minimal RFC 7693 BLAKE2b-512 (unkeyed) used exclusively by tests to generate real pre-hashed
    // Minisign ("ED") signatures verified by `minisign_verify` with `allow_legacy = false`.
    pub(crate) fn blake2b_512(input: &[u8]) -> [u8; 64] {
        const IV: [u64; 8] = [
            0x6a09_e667_f3bc_c908,
            0xbb67_ae85_84ca_a73b,
            0x3c6e_f372_fe94_f82b,
            0xa54f_f53a_5f1d_36f1,
            0x510e_527f_ade6_82d1,
            0x9b05_688c_2b3e_6c1f,
            0x1f83_d9ab_fb41_bd6b,
            0x5be0_cd19_137e_2179,
        ];
        const SIGMA: [[usize; 16]; 12] = [
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
            [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
            [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
            [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
            [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
            [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
            [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
            [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
            [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
            [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
            [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
        ];
        #[inline]
        fn g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
            v[d] = (v[d] ^ v[a]).rotate_right(32);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(24);
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
            v[d] = (v[d] ^ v[a]).rotate_right(16);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(63);
        }

        let mut h = IV;
        h[0] ^= 0x0101_0040; // fanout=1, depth=1, outlen=64
        let mut t: u128 = 0;
        let blocks = if input.is_empty() {
            1
        } else {
            input.len().div_ceil(128)
        };
        for idx in 0..blocks {
            let start = idx * 128;
            let end = (start + 128).min(input.len());
            let mut block = [0u8; 128];
            if start < end {
                block[..end - start].copy_from_slice(&input[start..end]);
            }
            t += (end.saturating_sub(start)) as u128;
            let last = idx + 1 == blocks;

            let mut m = [0u64; 16];
            for (i, chunk) in block.as_chunks::<8>().0.iter().enumerate() {
                m[i] = u64::from_le_bytes(*chunk);
            }
            let mut v = [0u64; 16];
            v[..8].copy_from_slice(&h);
            v[8..16].copy_from_slice(&IV);
            v[12] ^= t as u64;
            v[13] ^= (t >> 64) as u64;
            if last {
                v[14] = !v[14];
            }
            for s in &SIGMA {
                g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
                g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
                g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
                g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
                g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
                g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
                g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
                g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
            }
            for i in 0..8 {
                h[i] ^= v[i] ^ v[i + 8];
            }
        }
        let mut out = [0u8; 64];
        for (i, word) in h.iter().enumerate() {
            out[i * 8..(i + 1) * 8].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    pub(crate) fn make_test_keypair_and_sig(
        key_id: [u8; 8],
        payload: &[u8],
        trusted_comment: &str,
    ) -> (String, String) {
        let kp = Ed25519KeyPair::generate().unwrap();
        let pk_bytes = kp.public_key().as_ref();
        assert_eq!(pk_bytes.len(), 32);

        let mut pk_buf = Vec::with_capacity(42);
        pk_buf.extend_from_slice(b"Ed");
        pk_buf.extend_from_slice(&key_id);
        pk_buf.extend_from_slice(pk_bytes);
        let pubkey_b64 = B64.encode(&pk_buf);

        let digest = blake2b_512(payload);
        let sig = kp.sign(&digest);
        let sig_bytes = sig.as_ref();
        assert_eq!(sig_bytes.len(), 64);

        let mut global_msg = Vec::with_capacity(64 + trusted_comment.len());
        global_msg.extend_from_slice(sig_bytes);
        global_msg.extend_from_slice(trusted_comment.as_bytes());
        let global_sig = kp.sign(&global_msg);

        let mut line2 = Vec::with_capacity(74);
        line2.extend_from_slice(b"ED");
        line2.extend_from_slice(&key_id);
        line2.extend_from_slice(sig_bytes);

        let minisig = format!(
            "untrusted comment: test release signature\n{}\ntrusted comment: {trusted_comment}\n{}\n",
            B64.encode(&line2),
            B64.encode(global_sig.as_ref()),
        );
        (pubkey_b64, minisig)
    }

    /// Minimal fake ELF payload (>= 64 bytes) with valid `\x7fELF` header for tests.
    pub(crate) fn fake_elf_binary(tag: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
        bytes.extend_from_slice(tag);
        if bytes.len() < 64 {
            bytes.resize(64, 0);
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::{fake_elf_binary, make_test_keypair_and_sig};
    use super::*;

    #[test]
    fn embedded_release_public_keys_match_install_node_sh() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let install_sh_path = manifest_dir
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("deploy/install-node.sh");
        let text = std::fs::read_to_string(&install_sh_path).unwrap();

        let start = text
            .find("RELEASE_PUBLIC_KEYS=(")
            .expect("deploy/install-node.sh must define RELEASE_PUBLIC_KEYS=(");
        let rest = &text[start + "RELEASE_PUBLIC_KEYS=(".len()..];
        let end = rest.find(')').expect("unterminated RELEASE_PUBLIC_KEYS=(");
        let body = &rest[..end];
        let shell_keys: Vec<String> = body
            .lines()
            .filter_map(|line| {
                let trimmed = line.split('#').next()?.trim();
                let unquoted = trimmed.strip_prefix('"')?.strip_suffix('"')?;
                (!unquoted.is_empty()).then(|| unquoted.to_owned())
            })
            .collect();

        assert!(
            !shell_keys.is_empty(),
            "deploy/install-node.sh RELEASE_PUBLIC_KEYS must not be empty"
        );
        let rust_keys: Vec<String> = EMBEDDED_RELEASE_PUBLIC_KEYS
            .iter()
            .map(|k| (*k).to_owned())
            .collect();
        assert_eq!(
            rust_keys, shell_keys,
            "EMBEDDED_RELEASE_PUBLIC_KEYS in upgrade.rs must match RELEASE_PUBLIC_KEYS in deploy/install-node.sh"
        );
        for key in EMBEDDED_RELEASE_PUBLIC_KEYS {
            PublicKey::from_base64(key).expect("every embedded release key must decode cleanly");
        }
    }

    #[test]
    fn verifies_valid_minisig_with_key_rotation_and_rejects_tampering_and_downgrades() {
        let payload = fake_elf_binary(b"lab-node-release-binary");
        let current = Version::parse("0.2.0").unwrap();
        let target = Version::parse("0.3.0").unwrap();
        let triple = "x86_64-unknown-linux-gnu";
        let filename = release_asset_filename(&target, triple);
        let trusted =
            format!("timestamp:1760000000\tversion:{target}\ttarget:{triple}\tfile:{filename}");

        let (pubkey_b64, minisig) =
            make_test_keypair_and_sig([1, 2, 3, 4, 5, 6, 7, 8], &payload, &trusted);
        let (other_pk, _) = make_test_keypair_and_sig([9, 9, 9, 9, 9, 9, 9, 9], &payload, &trusted);

        // Key rotation: succeeds when the signing key is the second entry in the key slice.
        verify_signed_release_with_keys(
            &[&other_pk, &pubkey_b64],
            &current,
            &target,
            triple,
            &filename,
            false,
            &payload,
            &minisig,
        )
        .unwrap();

        // Streaming verifier succeeds and computes matching SHA-256.
        let mut copied = Vec::new();
        let (sha, bytes) = stream_verify_and_copy(
            payload.as_slice(),
            Some(&mut copied),
            MAX_RELEASE_BINARY_BYTES,
            &[&other_pk, &pubkey_b64],
            &target,
            triple,
            &filename,
            &minisig,
            true,
        )
        .unwrap();
        assert_eq!(copied, payload);
        assert_eq!(bytes, payload.len() as u64);
        assert_eq!(sha, hex::encode(Sha256::digest(&payload)));

        // Tampered binary fails.
        assert!(
            verify_signed_release(
                &pubkey_b64,
                &current,
                &target,
                triple,
                &filename,
                false,
                b"ELF-trojanized-binary",
                &minisig,
            )
            .is_err()
        );

        // Tampered trusted comment fails global signature verification.
        let tampered_sig = minisig.replace("version:0.3.0", "version:0.4.0");
        assert!(
            verify_signed_release(
                &pubkey_b64,
                &current,
                &Version::parse("0.4.0").unwrap(),
                triple,
                &filename,
                false,
                &payload,
                &tampered_sig,
            )
            .is_err()
        );

        // Wrong architecture rejected by trusted-comment check.
        assert!(
            verify_signed_release(
                &pubkey_b64,
                &current,
                &target,
                "aarch64-unknown-linux-gnu",
                &filename,
                false,
                &payload,
                &minisig,
            )
            .is_err()
        );

        // Wrong public key fails.
        assert!(
            verify_signed_release(
                &other_pk, &current, &target, triple, &filename, false, &payload, &minisig,
            )
            .is_err()
        );

        // Downgrade fails by default, succeeds with --allow-downgrade.
        let newer_current = Version::parse("0.5.0").unwrap();
        let err = verify_signed_release(
            &pubkey_b64,
            &newer_current,
            &target,
            triple,
            &filename,
            false,
            &payload,
            &minisig,
        )
        .unwrap_err();
        assert!(err.to_string().contains("downgrade"), "{err}");

        verify_signed_release(
            &pubkey_b64,
            &newer_current,
            &target,
            triple,
            &filename,
            true,
            &payload,
            &minisig,
        )
        .unwrap();
    }

    #[test]
    fn binary_magic_validates_elf_and_macho_and_rejects_garbage() {
        assert!(
            verify_binary_magic(&[0x7f, b'E', b'L', b'F', 2], "x86_64-unknown-linux-gnu").is_ok()
        );
        assert!(verify_binary_magic(b"#!/bin/sh", "x86_64-unknown-linux-gnu").is_err());

        assert!(verify_binary_magic(&[0xcf, 0xfa, 0xed, 0xfe], "aarch64-apple-darwin").is_ok());
        assert!(verify_binary_magic(&[0xca, 0xfe, 0xba, 0xbe], "aarch64-apple-darwin").is_ok());
        assert!(verify_binary_magic(&[0x7f, b'E', b'L', b'F'], "aarch64-apple-darwin").is_err());
    }

    #[test]
    fn disk_space_preflight_and_failed_versions_state_roundtrip() {
        assert!(check_staging_disk_space(100 * 1024 * 1024, Some(20 * 1024 * 1024)).is_ok());
        assert!(check_staging_disk_space(10 * 1024 * 1024, Some(20 * 1024 * 1024)).is_err());
        assert!(check_staging_disk_space(10 * 1024 * 1024, None).is_err());

        let tmp = tempfile::tempdir().unwrap();
        let root = updates_dir(tmp.path());
        assert!(load_update_state(&root).unwrap().failed_versions.is_empty());

        record_failed_version(&root, "v0.4.0").unwrap();
        record_failed_version(&root, "0.4.0").unwrap(); // deduplicated
        let loaded = load_update_state(&root).unwrap();
        assert_eq!(loaded.failed_versions, vec!["0.4.0".to_owned()]);

        assert!(clear_failed_version(&root, "v0.4.0").unwrap());
        assert!(!clear_failed_version(&root, "0.4.0").unwrap());
        assert!(load_update_state(&root).unwrap().failed_versions.is_empty());
    }

    #[test]
    fn validates_pinned_release_origin_and_atomic_binary_swap() {
        let target = Version::parse("1.2.3").unwrap();
        let (file, bin_url, sig_url) =
            release_asset_urls(OFFICIAL_RELEASE_ORIGIN, &target, "x86_64-unknown-linux-gnu")
                .unwrap();
        assert_eq!(file, "lab-node-v1.2.3-x86_64-unknown-linux-gnu");
        assert!(bin_url.starts_with("https://"));
        assert_eq!(sig_url, format!("{bin_url}.minisig"));

        let (cfile, cbin, csig) = controller_release_asset_urls(
            "https://testlab.example.com/",
            &target,
            "x86_64-unknown-linux-gnu",
        );
        assert_eq!(cfile, file);
        assert_eq!(
            cbin,
            "https://testlab.example.com/api/node/releases/v1.2.3/lab-node-v1.2.3-x86_64-unknown-linux-gnu"
        );
        assert_eq!(csig, format!("{cbin}.minisig"));

        assert!(validate_release_origin("http://evil.example.com/releases").is_err());
        assert!(validate_release_origin("https://example.com/releases?foo=bar").is_err());

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("lab-node");
        std::fs::write(&dest, b"old-bin").unwrap();
        atomic_replace_binary(&dest, b"new-bin-bytes").unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new-bin-bytes");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[test]
    fn release_redirect_policy_allows_github_cdn_and_blocks_evil_or_private_targets() {
        let allowed: Vec<String> = RELEASE_ALLOWED_HOSTS
            .iter()
            .map(|h| (*h).to_owned())
            .collect();

        for ok in [
            "https://github.com/Isaac-Duarte/testlab/releases/download/v1.0.0/bin",
            "https://objects.githubusercontent.com/github-production-release-asset/123",
            "https://release-assets.githubusercontent.com/github-production-release-asset/456",
        ] {
            let url = reqwest::Url::parse(ok).unwrap();
            assert!(
                validate_release_redirect_url(&url, &allowed, false).is_ok(),
                "{ok} must be allowed"
            );
        }

        for bad in [
            "http://objects.githubusercontent.com/downgraded-to-http",
            "https://evil.example.com/trojan",
            "https://127.0.0.1/ssrf",
            "https://169.254.169.254/latest/meta-data/",
            "https://[::ffff:127.0.0.1]/ssrf",
            "https://user:pass@objects.githubusercontent.com/creds",
        ] {
            let url = reqwest::Url::parse(bad).unwrap();
            assert!(
                validate_release_redirect_url(&url, &allowed, false).is_err(),
                "{bad} must be rejected"
            );
        }

        let bad_ip_url = reqwest::Url::parse("https://127.0.0.1/asset").unwrap();
        assert!(validate_release_redirect_url(&bad_ip_url, &["127.0.0.1".into()], false).is_err());
    }

    #[tokio::test]
    async fn release_client_follows_allowlisted_redirects_and_rejects_disallowed_or_oversized() {
        use axum::Router;
        use axum::http::{StatusCode, header::LOCATION};
        use axum::response::IntoResponse;
        use axum::routing::get;

        let cdn_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdn_addr = cdn_listener.local_addr().unwrap();
        let cdn_app = Router::new()
            .route(
                "/asset",
                get(|| async { (StatusCode::OK, b"signed-bin".to_vec()) }),
            )
            .route(
                "/huge",
                get(|| async { (StatusCode::OK, vec![b'z'; 4096]) }),
            );
        let cdn_handle = tokio::spawn(async move {
            let _ = axum::serve(cdn_listener, cdn_app).await;
        });

        let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_app = Router::new()
            .route(
                "/ok-redirect",
                get(move || async move {
                    (
                        StatusCode::FOUND,
                        [(
                            LOCATION,
                            format!("http://127.0.0.1:{}/asset", cdn_addr.port()),
                        )],
                    )
                        .into_response()
                }),
            )
            .route(
                "/evil-redirect",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(LOCATION, "https://evil.example.com/malware")],
                    )
                        .into_response()
                }),
            )
            .route(
                "/loop",
                get(move || async move {
                    (
                        StatusCode::FOUND,
                        [(
                            LOCATION,
                            format!("http://127.0.0.1:{}/loop", origin_addr.port()),
                        )],
                    )
                        .into_response()
                }),
            );
        let origin_handle = tokio::spawn(async move {
            let _ = axum::serve(origin_listener, origin_app).await;
        });

        let cancel = CancellationToken::new();
        let test_client =
            build_release_client_with_policy(None, vec!["127.0.0.1".into()], true).unwrap();
        let resp = test_client
            .get(format!("http://{origin_addr}/ok-redirect"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            read_capped_body(resp, 1024, "asset", &cancel)
                .await
                .unwrap(),
            b"signed-bin"
        );

        assert!(
            test_client
                .get(format!("http://{origin_addr}/evil-redirect"))
                .send()
                .await
                .is_err()
        );
        assert!(
            test_client
                .get(format!("http://{origin_addr}/loop"))
                .send()
                .await
                .is_err()
        );

        let huge_resp = test_client
            .get(format!("http://{cdn_addr}/huge"))
            .send()
            .await
            .unwrap();
        assert!(
            read_capped_body(huge_resp, 1024, "huge", &cancel)
                .await
                .is_err()
        );

        // Production release client enforces https_only + SafeDnsResolver + .no_proxy() and blocks
        // both plaintext loopback IP and localhost hostnames.
        let prod_client = build_release_client(None).unwrap();
        assert!(
            prod_client
                .get(format!("http://{cdn_addr}/asset"))
                .send()
                .await
                .is_err()
        );
        assert!(
            prod_client
                .get(format!("https://localhost:{}/asset", cdn_addr.port()))
                .send()
                .await
                .is_err()
        );

        // Streaming verifier rejects payloads exceeding max_bytes without buffering the full stream.
        let oversized = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 9, 9, 9, 9];
        let target = Version::parse("0.5.0").unwrap();
        let triple = "x86_64-unknown-linux-gnu";
        let fname = release_asset_filename(&target, triple);
        let trusted =
            format!("timestamp:1760000000\tversion:{target}\ttarget:{triple}\tfile:{fname}");
        let (pk, sig) = make_test_keypair_and_sig([2, 2, 2, 2, 2, 2, 2, 2], &oversized, &trusted);
        let cap_err = stream_verify_and_copy(
            oversized.as_slice(),
            Option::<&mut Vec<u8>>::None,
            8,
            &[pk.as_str()],
            &target,
            triple,
            &fname,
            &sig,
            true,
        )
        .unwrap_err();
        assert!(cap_err.to_string().contains("exceeds maximum"), "{cap_err}");

        // Controller release client enforces redirect::Policy::none() (returns 302 without following).
        let ctrl_client = build_controller_release_client(None).unwrap();
        let redir = ctrl_client
            .get(format!("http://{origin_addr}/evil-redirect"))
            .send()
            .await
            .unwrap();
        assert_eq!(redir.status(), StatusCode::FOUND);

        cdn_handle.abort();
        origin_handle.abort();
    }

    #[tokio::test]
    async fn stage_release_supports_controller_first_and_github_404_fallback() {
        use axum::Router;
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::get;

        let payload = fake_elf_binary(b"controller-and-github-test-v0.4.0");
        let expected_sha = hex::encode(Sha256::digest(&payload));
        let current = Version::parse("0.3.0").unwrap();
        let target = Version::parse("0.4.0").unwrap();
        let triple = "x86_64-unknown-linux-gnu";
        let filename = release_asset_filename(&target, triple);
        let trusted =
            format!("timestamp:1760000000\tversion:{target}\ttarget:{triple}\tfile:{filename}");
        let (pubkey_b64, minisig) =
            make_test_keypair_and_sig([4, 5, 6, 7, 8, 9, 10, 11], &payload, &trusted);

        // Mock controller server that hosts v0.4.0 only when Authorized with Bearer + CF headers.
        let ctrl_bin = payload.clone();
        let ctrl_sig = minisig.clone();
        let ctrl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ctrl_addr = ctrl_listener.local_addr().unwrap();
        let ctrl_path = format!("/api/node/releases/v{target}/{filename}");
        let ctrl_sig_path = format!("{ctrl_path}.minisig");
        let ctrl_app = Router::new()
            .route(
                &ctrl_path,
                get(move |headers: HeaderMap| {
                    let b = ctrl_bin.clone();
                    async move {
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some("Bearer labnode_test_tok")
                            || headers
                                .get("cf-access-client-id")
                                .and_then(|v| v.to_str().ok())
                                != Some("cf-id")
                            || headers
                                .get("cf-access-client-secret")
                                .and_then(|v| v.to_str().ok())
                                != Some("cf-sec")
                        {
                            return (StatusCode::UNAUTHORIZED, Vec::new());
                        }
                        (StatusCode::OK, b)
                    }
                }),
            )
            .route(
                &ctrl_sig_path,
                get(move |headers: HeaderMap| {
                    let s = ctrl_sig.clone();
                    async move {
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some("Bearer labnode_test_tok")
                        {
                            return (StatusCode::UNAUTHORIZED, String::new());
                        }
                        (StatusCode::OK, s)
                    }
                }),
            );
        let ctrl_handle = tokio::spawn(async move {
            let _ = axum::serve(ctrl_listener, ctrl_app).await;
        });

        // Mock empty controller server (always 404) + mock GitHub server hosting v0.4.0.
        let empty_ctrl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let empty_ctrl_addr = empty_ctrl_listener.local_addr().unwrap();
        let empty_ctrl_handle = tokio::spawn(async move {
            let _ = axum::serve(empty_ctrl_listener, Router::new()).await;
        });

        let gh_bin = payload.clone();
        let gh_sig = minisig.clone();
        let gh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gh_addr = gh_listener.local_addr().unwrap();
        let gh_path = format!("/v{target}/{filename}");
        let gh_sig_path = format!("{gh_path}.minisig");
        let gh_app = Router::new()
            .route(
                &gh_path,
                get(move |headers: HeaderMap| {
                    let b = gh_bin.clone();
                    async move {
                        // GitHub client must NEVER send controller auth headers.
                        assert!(headers.get("authorization").is_none());
                        assert!(headers.get("cf-access-client-secret").is_none());
                        (StatusCode::OK, b)
                    }
                }),
            )
            .route(
                &gh_sig_path,
                get(move |headers: HeaderMap| {
                    let s = gh_sig.clone();
                    async move {
                        assert!(headers.get("authorization").is_none());
                        (StatusCode::OK, s)
                    }
                }),
            );
        let gh_handle = tokio::spawn(async move {
            let _ = axum::serve(gh_listener, gh_app).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let tok = Zeroizing::new("labnode_test_tok".to_owned());
        let cf = ("cf-id".to_owned(), Zeroizing::new("cf-sec".to_owned()));
        let sink = StageProgressSink::default();
        let cancel = CancellationToken::new();

        // 1. Auto mode fetches from controller first when hosted.
        let ctrl_base = format!("http://{ctrl_addr}");
        let gh_base = format!("http://{gh_addr}");
        let keys = [pubkey_b64.as_str()];
        let staged = stage_release_update(
            &StageReleaseParams {
                update_source: UpdateSource::Auto,
                controller_http_base: Some(&ctrl_base),
                node_token: Some(&tok),
                cf_service_token: Some(&cf),
                ca_cert: None,
                data_dir: tmp.path(),
                current_version: &current,
                target_version: &target,
                target_triple: triple,
                public_keys: &keys,
                github_origin: &gh_base,
                allow_private_github: true,
                allow_downgrade: false,
                check_magic: true,
                enforce_codesign: false,
            },
            &sink,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(staged.fetched_from, UpdateSource::Controller);
        assert_eq!(staged.sha256, expected_sha);
        assert_eq!(std::fs::read(&staged.staged_binary_path).unwrap(), payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir_mode = std::fs::metadata(staging_dir(tmp.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let file_mode = std::fs::metadata(&staged.staged_binary_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        // 2. Auto mode falls back to GitHub when controller returns 404.
        let empty_base = format!("http://{empty_ctrl_addr}");
        let fallback = stage_release_update(
            &StageReleaseParams {
                update_source: UpdateSource::Auto,
                controller_http_base: Some(&empty_base),
                node_token: Some(&tok),
                cf_service_token: None,
                ca_cert: None,
                data_dir: tmp.path(),
                current_version: &current,
                target_version: &target,
                target_triple: triple,
                public_keys: &keys,
                github_origin: &gh_base,
                allow_private_github: true,
                allow_downgrade: false,
                check_magic: true,
                enforce_codesign: false,
            },
            &sink,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(fallback.fetched_from, UpdateSource::Github);
        assert_eq!(fallback.sha256, expected_sha);

        // 3. Controller-only mode fails on 404 (no fallback).
        let err = stage_release_update(
            &StageReleaseParams {
                update_source: UpdateSource::Controller,
                controller_http_base: Some(&empty_base),
                node_token: Some(&tok),
                cf_service_token: None,
                ca_cert: None,
                data_dir: tmp.path(),
                current_version: &current,
                target_version: &target,
                target_triple: triple,
                public_keys: &keys,
                github_origin: &gh_base,
                allow_private_github: true,
                allow_downgrade: false,
                check_magic: true,
                enforce_codesign: false,
            },
            &sink,
            &cancel,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");

        ctrl_handle.abort();
        empty_ctrl_handle.abort();
        gh_handle.abort();
    }
}
