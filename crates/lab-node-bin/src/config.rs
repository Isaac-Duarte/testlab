//! Unified `lab-node` configuration, URL/TLS policy enforcement, and `0600` secret file helpers.

use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Default config file path on Linux (`/etc/lab-node/config.toml`).
pub const LINUX_DEFAULT_CONFIG_PATH: &str = "/etc/lab-node/config.toml";
/// Default token file path on Linux (`/etc/lab-node/node.token`).
pub const LINUX_DEFAULT_TOKEN_PATH: &str = "/etc/lab-node/node.token";
/// Default VM/cache data directory on Linux (`/var/lib/lab-node`).
pub const LINUX_DEFAULT_DATA_DIR: &str = "/var/lib/lab-node";

/// Return the platform-default config path:
/// - Linux: `/etc/lab-node/config.toml`
/// - macOS: `~/.config/lab-node/config.toml`
pub fn default_config_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home_dir()
            .map(|h| h.join(".config/lab-node/config.toml"))
            .unwrap_or_else(|| PathBuf::from("lab-node.toml"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        PathBuf::from(LINUX_DEFAULT_CONFIG_PATH)
    }
}

/// Return the platform-default `0600` token path:
/// - Linux: `/etc/lab-node/node.token`
/// - macOS: `~/.config/lab-node/node.token`
pub fn default_token_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home_dir()
            .map(|h| h.join(".config/lab-node/node.token"))
            .unwrap_or_else(|| PathBuf::from("node.token"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        PathBuf::from(LINUX_DEFAULT_TOKEN_PATH)
    }
}

/// Return the platform-default data directory:
/// - Linux: `/var/lib/lab-node`
/// - macOS: `~/.local/share/lab-node`
pub fn default_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home_dir()
            .map(|h| h.join(".local/share/lab-node"))
            .unwrap_or_else(|| PathBuf::from("/tmp/lab-node"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        PathBuf::from(LINUX_DEFAULT_DATA_DIR)
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Release asset download source policy for remote worker updates.
///
/// Testlab uses strictly self-hosted controller-hosted releases (`GET {controller}/api/node/releases/...`).
/// Legacy `update_source = "auto"` configs are accepted and normalized to `Controller`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateSource {
    /// Fetch release binaries and `.minisig` signatures exclusively from the controller.
    #[default]
    Controller,
}

impl UpdateSource {
    /// Canonical lowercase string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Controller => "controller",
        }
    }
}

impl fmt::Display for UpdateSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for UpdateSource {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "controller" | "auto" => Ok(Self::Controller),
            "github" => bail!(
                "invalid update_source \"github\"; Testlab uses self-hosted controller releases only (expected \"controller\")"
            ),
            other => bail!("invalid update_source {other:?}; expected \"controller\""),
        }
    }
}

impl<'de> Deserialize<'de> for UpdateSource {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

const fn default_auto_update() -> bool {
    true
}

/// Persistent worker configuration stored in TOML (secrets live in `0600` files, never inline).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerConfig {
    /// Controller base URL (`https://testlab.example.com` or loopback `http://127.0.0.1:7610`).
    pub server_url: String,
    /// Persistent node identifier assigned by `labd` during `lab-node join`.
    pub node_id: String,
    /// Human-friendly display name reported in `Hello`.
    pub node_name: String,
    /// Path to a `0600` file holding the persistent `labnode_...` bearer token.
    pub token_file: PathBuf,
    /// Optional PEM CA bundle path (`--ca-cert`) trusted for controller HTTPS/WSS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<PathBuf>,
    /// Explicitly allow plaintext `http://` / `ws://` to non-loopback hosts (`--insecure-http`).
    #[serde(default)]
    pub insecure_http: bool,
    /// Optional explicit storage origin opt-in (`--allow-storage-origin`) for LAN MinIO/Garage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_storage_origin: Option<String>,
    /// Optional read-only local artifact directory for co-located `LocalFS` fast-path cloning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_artifact_dir: Option<PathBuf>,
    /// Optional maximum node image cache size in GiB before safe LRU eviction runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cache_gib: Option<u64>,
    /// Local data directory for VM disks, image cache (`cache/sha256/`), and transfer staging.
    pub data_dir: PathBuf,
    /// Local host RAM reserve floor in MiB (combined with server override via `max`).
    pub memory_reserve_mib: u64,
    /// Optional concurrent VM cap (`None` = unlimited on KVM; `Some(1..=2)` on macOS Tart).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vms: Option<u32>,
    /// libvirt connection URI on Linux (default `"qemu:///system"`).
    pub libvirt_uri: String,
    /// Default libvirt network name on Linux (default `"default"`).
    pub default_network: String,
    /// Domain name prefix managed by Testlab on Linux (default `"tl-"`).
    pub name_prefix: String,
    /// `tc` command prefix used for Linux network shaping (default `["tc"]`).
    pub tc_command: Vec<String>,
    /// Path or binary name for the Tart CLI on macOS (default `"tart"`).
    pub tart_bin: String,
    /// Default Tart virtual display resolution on macOS (default `"1440x900"`).
    pub display: String,
    /// Pass `--suspendable` to `tart run` on macOS (default `true`).
    pub suspendable: bool,
    /// Optional Cloudflare Access Service Token client ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cf_client_id: Option<String>,
    /// Optional path to a `0600` file containing the Cloudflare Access Service Token secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cf_client_secret_file: Option<PathBuf>,
    /// Allow controller-orchestrated remote updates when the OS updater is ready (default `true`).
    #[serde(default = "default_auto_update")]
    pub auto_update: bool,
    /// Release asset download source (self-hosted `"controller"` only; legacy `"auto"` accepted).
    #[serde(default)]
    pub update_source: UpdateSource,
}

impl fmt::Debug for WorkerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerConfig")
            .field("server_url", &self.server_url)
            .field("node_id", &self.node_id)
            .field("node_name", &self.node_name)
            .field("token_file", &self.token_file)
            .field("ca_cert", &self.ca_cert)
            .field("insecure_http", &self.insecure_http)
            .field("allow_storage_origin", &self.allow_storage_origin)
            .field("local_artifact_dir", &self.local_artifact_dir)
            .field("max_cache_gib", &self.max_cache_gib)
            .field("data_dir", &self.data_dir)
            .field("memory_reserve_mib", &self.memory_reserve_mib)
            .field("max_vms", &self.max_vms)
            .field("libvirt_uri", &self.libvirt_uri)
            .field("default_network", &self.default_network)
            .field("name_prefix", &self.name_prefix)
            .field("tc_command", &self.tc_command)
            .field("tart_bin", &self.tart_bin)
            .field("display", &self.display)
            .field("suspendable", &self.suspendable)
            .field("cf_client_id", &self.cf_client_id)
            .field(
                "cf_client_secret_file",
                &self.cf_client_secret_file.as_ref().map(|_| "<configured>"),
            )
            .field("auto_update", &self.auto_update)
            .field("update_source", &self.update_source)
            .finish()
    }
}

impl Default for WorkerConfig {
    fn default() -> Self {
        #[cfg(target_os = "macos")]
        let (memory_reserve_mib, max_vms) = (16_384, Some(1));
        #[cfg(not(target_os = "macos"))]
        let (memory_reserve_mib, max_vms) = (8_192, None);

        Self {
            server_url: String::new(),
            node_id: String::new(),
            node_name: String::new(),
            token_file: default_token_path(),
            ca_cert: None,
            insecure_http: false,
            allow_storage_origin: None,
            local_artifact_dir: None,
            max_cache_gib: None,
            data_dir: default_data_dir(),
            memory_reserve_mib,
            max_vms,
            libvirt_uri: "qemu:///system".into(),
            default_network: "default".into(),
            name_prefix: "tl-".into(),
            tc_command: vec!["tc".into()],
            tart_bin: "tart".into(),
            display: "1440x900".into(),
            suspendable: true,
            cf_client_id: None,
            cf_client_secret_file: None,
            auto_update: true,
            update_source: UpdateSource::Controller,
        }
    }
}

impl WorkerConfig {
    /// Load configuration from `path` and apply `LAB_NODE_*` environment overrides WITHOUT
    /// validating yet, returning `Ok(None)` ONLY when `path` does not exist.
    ///
    /// Parse errors and non-`NotFound` I/O errors (such as permission denied) are propagated so
    /// callers never silently ignore a corrupt or unreadable config file.
    pub fn load_optional_unvalidated(path: &Path) -> anyhow::Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to read config {}", path.display()));
            }
        };
        let mut cfg: Self =
            toml::from_str(&text).with_context(|| format!("invalid TOML in {}", path.display()))?;
        cfg.apply_env(|k| std::env::var(k).ok())?;
        Ok(Some(cfg))
    }

    /// Load configuration from `path` and apply `LAB_NODE_*` environment overrides WITHOUT
    /// validating yet, so callers can layer CLI overrides (e.g. `--insecure-http`) before
    /// invoking [`Self::validate`].
    pub fn load_unvalidated(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let mut cfg: Self =
            toml::from_str(&text).with_context(|| format!("invalid TOML in {}", path.display()))?;
        cfg.apply_env(|k| std::env::var(k).ok())?;
        Ok(cfg)
    }

    /// Load configuration from `path`, apply `LAB_NODE_*` environment overrides, and validate.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let mut cfg = Self::load_unvalidated(path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Parse TOML text into a [`WorkerConfig`] without running disk I/O.
    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// Render this configuration as clean TOML text.
    pub fn to_toml_string(&self) -> anyhow::Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Write this configuration atomically to `path` with mode `0644`.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let rendered = self.to_toml_string()?;
        write_atomic_file(path, rendered.as_bytes(), 0o644)
    }

    /// Apply `LAB_NODE_*` environment overrides via an injectable lookup closure.
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) -> anyhow::Result<()> {
        let non_empty = |v: String| {
            let t = v.trim();
            (!t.is_empty()).then(|| t.to_owned())
        };
        if let Some(v) = get("LAB_NODE_SERVER_URL").and_then(non_empty) {
            self.server_url = v;
        }
        if let Some(v) = get("LAB_NODE_ID").and_then(non_empty) {
            self.node_id = v;
        }
        if let Some(v) = get("LAB_NODE_NAME").and_then(non_empty) {
            self.node_name = v;
        }
        if let Some(v) = get("LAB_NODE_TOKEN_FILE").and_then(non_empty) {
            self.token_file = PathBuf::from(v);
        }
        if let Some(v) = get("LAB_NODE_CA_CERT").and_then(non_empty) {
            self.ca_cert = Some(PathBuf::from(v));
        }
        if let Some(v) = get("LAB_NODE_INSECURE_HTTP").and_then(non_empty) {
            self.insecure_http = parse_env_bool(&v, "LAB_NODE_INSECURE_HTTP")?;
        }
        if let Some(v) = get("LAB_NODE_ALLOW_STORAGE_ORIGIN").and_then(non_empty) {
            self.allow_storage_origin = Some(v);
        }
        if let Some(v) = get("LAB_NODE_LOCAL_ARTIFACT_DIR").and_then(non_empty) {
            self.local_artifact_dir = Some(PathBuf::from(v));
        }
        if let Some(v) = get("LAB_NODE_MAX_CACHE_GIB").and_then(non_empty) {
            self.max_cache_gib = Some(
                v.parse()
                    .context("LAB_NODE_MAX_CACHE_GIB must be an integer")?,
            );
        }
        if let Some(v) = get("LAB_NODE_DATA_DIR").and_then(non_empty) {
            self.data_dir = PathBuf::from(v);
        }
        if let Some(v) = get("LAB_NODE_MEMORY_RESERVE_MIB").and_then(non_empty) {
            self.memory_reserve_mib = v
                .parse()
                .context("LAB_NODE_MEMORY_RESERVE_MIB must be an integer")?;
        }
        if let Some(v) = get("LAB_NODE_MAX_VMS").and_then(non_empty) {
            self.max_vms = Some(v.parse().context("LAB_NODE_MAX_VMS must be an integer")?);
        }
        if let Some(v) = get("CF_ACCESS_CLIENT_ID").and_then(non_empty) {
            self.cf_client_id = Some(v);
        }
        if let Some(v) = get("CF_ACCESS_CLIENT_SECRET_FILE").and_then(non_empty) {
            self.cf_client_secret_file = Some(PathBuf::from(v));
        }
        if let Some(v) = get("LAB_NODE_AUTO_UPDATE").and_then(non_empty) {
            self.auto_update = parse_env_bool(&v, "LAB_NODE_AUTO_UPDATE")?;
        }
        if let Some(v) = get("LAB_NODE_UPDATE_SOURCE").and_then(non_empty) {
            self.update_source = v.parse()?;
        }
        Ok(())
    }

    /// Validate URL policy, node identifiers, and optional storage origin settings.
    pub fn validate(&mut self) -> anyhow::Result<()> {
        self.server_url = validate_server_url(&self.server_url, self.insecure_http)?;
        if self.node_id.trim().is_empty() {
            bail!("node_id must not be empty");
        }
        if self.node_name.trim().is_empty() {
            self.node_name = self.node_id.clone();
        }
        if self.data_dir.as_os_str().is_empty() {
            bail!("data_dir must not be empty");
        }
        if let Some(origin) = &self.allow_storage_origin {
            validate_origin_syntax(origin)?;
        }
        if self.tc_command.is_empty() {
            self.tc_command = vec!["tc".into()];
        }
        Ok(())
    }

    /// Derive the controller HTTP(S) base URL (without trailing slash or `/api/node/ws`).
    pub fn http_base_url(&self) -> anyhow::Result<String> {
        server_url_to_http_base(&self.server_url, self.insecure_http)
    }

    /// Derive the controller WebSocket URL (`wss://<host>/api/node/ws` or loopback `ws://...`).
    pub fn ws_url(&self) -> anyhow::Result<String> {
        server_url_to_ws_url(&self.server_url, self.insecure_http)
    }

    /// Load the persistent node bearer token from `token_file`.
    pub fn load_token(&self) -> anyhow::Result<Zeroizing<String>> {
        read_secret_file(&self.token_file)
    }

    /// Load optional Cloudflare Access Service Token `(client_id, client_secret)`.
    pub fn load_cf_service_token(&self) -> anyhow::Result<Option<(String, Zeroizing<String>)>> {
        match (&self.cf_client_id, &self.cf_client_secret_file) {
            (Some(cid), Some(sec_path)) => {
                let secret = read_secret_file(sec_path)?;
                Ok(Some((cid.clone(), secret)))
            }
            (None, None) => Ok(None),
            _ => bail!(
                "both cf_client_id and cf_client_secret_file must be set together when using Cloudflare Access Service Tokens"
            ),
        }
    }
}

fn parse_env_bool(val: &str, name: &str) -> anyhow::Result<bool> {
    match val.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        _ => bail!("{name} must be true/false/1/0, got {val:?}"),
    }
}

/// Parse and validate a controller URL (`https://`, `wss://`, or loopback `http://`/`ws://`;
/// non-loopback plaintext requires `insecure_http = true`).
///
/// Rejects embedded credentials, query strings, and fragments so tokens never travel in URLs.
pub fn validate_server_url(raw: &str, insecure_http: bool) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("server_url must not be empty");
    }
    let parsed = reqwest::Url::parse(trimmed)
        .with_context(|| format!("invalid controller URL {trimmed:?}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("controller URL must not contain embedded username/password credentials");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("controller URL must not contain query parameters or fragments");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("controller URL {trimmed:?} is missing a host"))?;
    match parsed.scheme() {
        "https" | "wss" => {}
        "http" | "ws" => {
            if !is_loopback_host(host) && !insecure_http {
                bail!(
                    "refusing plaintext {}:// connection to non-loopback host {host:?}; use https:// (or pass --insecure-http for trusted LAN testing)",
                    parsed.scheme()
                );
            }
        }
        other => bail!("unsupported controller URL scheme {other:?}; expected https:// or wss://"),
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

/// Convert a validated controller URL (`https://`, `http://`, `wss://`, or `ws://`) into an
/// HTTP(S) base URL without `/api/node/ws` or trailing `/`.
pub fn server_url_to_http_base(raw: &str, insecure_http: bool) -> anyhow::Result<String> {
    let valid = validate_server_url(raw, insecure_http)?;
    let http = if let Some(rest) = valid.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = valid.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        valid
    };
    Ok(http
        .trim_end_matches('/')
        .strip_suffix("/api/node/ws")
        .unwrap_or(http.trim_end_matches('/'))
        .to_owned())
}

/// Convert a validated controller URL into the full Protocol v2 WebSocket URL (`/api/node/ws`).
pub fn server_url_to_ws_url(raw: &str, insecure_http: bool) -> anyhow::Result<String> {
    let base = server_url_to_http_base(raw, insecure_http)?;
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base
    };
    Ok(format!("{ws_base}/api/node/ws"))
}

/// Returns `true` when `host` is a loopback address (`127.0.0.1`, `::1`, `[::1]`, or `localhost`).
pub fn is_loopback_host(host: &str) -> bool {
    lab_node_worker::is_loopback_host(host)
}

/// Validate an explicit storage origin (`https://host[:port]` or `http://host[:port]` with no
/// path/query/userinfo).
pub fn validate_origin_syntax(origin: &str) -> anyhow::Result<String> {
    lab_node_worker::validate_origin_url(origin).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Write a secret file atomically with strict `0600` Unix permissions.
pub fn write_secret_file_0600(path: &Path, secret: &str) -> anyhow::Result<()> {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        bail!("refusing to write empty secret to {}", path.display());
    }
    let mut bytes = Zeroizing::new(trimmed.as_bytes().to_vec());
    bytes.push(b'\n');
    write_atomic_file(path, &bytes, 0o600)
}

/// Maximum secret file size read into memory (64 KiB).
const MAX_SECRET_FILE_BYTES: u64 = 64 * 1024;

/// Read a trimmed secret from a regular (non-symlink) file at `path`, warning if Unix file
/// permissions allow group/world access.
pub fn read_secret_file(path: &Path) -> anyhow::Result<Zeroizing<String>> {
    let link_meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat secret file {}", path.display()))?;
    if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
        bail!(
            "refusing to read secret from symlink or non-regular file {}",
            path.display()
        );
    }
    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to open secret file {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("failed to stat open secret file {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "refusing to read secret from non-regular file {}",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(
                path = %path.display(),
                mode = format!("{mode:04o}"),
                "secret file has overly broad permissions; expected 0600"
            );
        }
    }
    let mut raw = Zeroizing::new(String::new());
    file.take(MAX_SECRET_FILE_BYTES + 1)
        .read_to_string(&mut raw)
        .with_context(|| format!("failed to read secret file {}", path.display()))?;
    if raw.len() as u64 > MAX_SECRET_FILE_BYTES {
        bail!(
            "secret file {} exceeds {MAX_SECRET_FILE_BYTES} byte limit",
            path.display()
        );
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("secret file {} is empty", path.display());
    }
    Ok(Zeroizing::new(trimmed.to_owned()))
}

/// Write `contents` to a sibling temp file, set `mode` via `fchmod`, `sync_all()`, atomically
/// rename over `path`, and best-effort `fsync` the parent directory on Unix.
pub fn write_atomic_file(path: &Path, contents: &[u8], mode: u32) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let mut tmp = tempfile::Builder::new()
        .prefix(".lab-node-tmp-")
        .tempfile_in(parent)
        .with_context(|| format!("failed to create temp file in {}", parent.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("failed to set mode {mode:04o} on temp file"))?;
    }

    std::io::Write::write_all(&mut tmp, contents)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .map_err(|e| anyhow::anyhow!("failed to persist {}: {}", path.display(), e.error))?;
    lab_node_proto::fsutil::sync_parent_dir(path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_enforces_https_and_loopback_policy() {
        assert_eq!(
            server_url_to_ws_url("https://testlab.example.com/", false).unwrap(),
            "wss://testlab.example.com/api/node/ws"
        );
        assert_eq!(
            server_url_to_ws_url("http://127.0.0.1:7610", false).unwrap(),
            "ws://127.0.0.1:7610/api/node/ws"
        );
        assert_eq!(
            server_url_to_ws_url("http://[::1]:7610/api/node/ws", false).unwrap(),
            "ws://[::1]:7610/api/node/ws"
        );
        assert_eq!(
            server_url_to_http_base("wss://testlab.example.com/api/node/ws", false).unwrap(),
            "https://testlab.example.com"
        );

        // Non-loopback http:// rejected without --insecure-http.
        let err = validate_server_url("http://192.168.1.50:7610", false).unwrap_err();
        assert!(err.to_string().contains("--insecure-http"), "{err}");
        // Allowed when --insecure-http is explicitly set.
        assert_eq!(
            server_url_to_ws_url("http://192.168.1.50:7610", true).unwrap(),
            "ws://192.168.1.50:7610/api/node/ws"
        );

        // Query strings (e.g. token in URL) and embedded credentials are always rejected.
        assert!(validate_server_url("https://example.com?token=secret", false).is_err());
        assert!(validate_server_url("https://user:pass@example.com", false).is_err());

        // Uppercase schemes normalize cleanly so http/ws conversions never fail.
        assert_eq!(
            server_url_to_ws_url("HTTPS://Example.COM/", false).unwrap(),
            "wss://example.com/api/node/ws"
        );
        assert_eq!(
            server_url_to_http_base("WSS://Example.COM/api/node/ws", false).unwrap(),
            "https://example.com"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_secret_file_rejects_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real.token");
        let link = tmp.path().join("link.token");
        write_secret_file_0600(&real, "secret-value").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = read_secret_file(&link).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
    }

    #[test]
    fn secret_file_written_with_0600_and_config_roundtrips() {
        let tmp = tempfile::tempdir().unwrap();
        let tok_path = tmp.path().join("node.token");
        write_secret_file_0600(&tok_path, "labnode_1234abcd_secret").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&tok_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        assert_eq!(
            read_secret_file(&tok_path).unwrap().as_str(),
            "labnode_1234abcd_secret"
        );

        let cfg_path = tmp.path().join("config.toml");
        let cfg = WorkerConfig {
            server_url: "https://lab.example.com".into(),
            node_id: "kvm-1".into(),
            node_name: "KVM Host 1".into(),
            token_file: tok_path,
            data_dir: tmp.path().join("data"),
            local_artifact_dir: Some(tmp.path().join("goldens")),
            ..WorkerConfig::default()
        };
        cfg.save(&cfg_path).unwrap();
        let loaded = WorkerConfig::load(&cfg_path).unwrap();
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn auto_update_and_update_source_defaults_and_env_overrides() {
        let mut cfg = WorkerConfig::from_toml(
            r#"
server_url = "https://lab.example.com"
node_id = "kvm-1"
node_name = "KVM 1"
"#,
        )
        .unwrap();
        assert!(cfg.auto_update);
        assert_eq!(cfg.update_source, UpdateSource::Controller);

        // Legacy `update_source = "auto"` in existing config files normalizes to `Controller`.
        let legacy = WorkerConfig::from_toml(
            r#"
server_url = "https://lab.example.com"
node_id = "kvm-1"
node_name = "KVM 1"
update_source = "auto"
"#,
        )
        .unwrap();
        assert_eq!(legacy.update_source, UpdateSource::Controller);

        cfg.apply_env(|k| match k {
            "LAB_NODE_AUTO_UPDATE" => Some("false".into()),
            "LAB_NODE_UPDATE_SOURCE" => Some("controller".into()),
            _ => None,
        })
        .unwrap();
        assert!(!cfg.auto_update);
        assert_eq!(cfg.update_source, UpdateSource::Controller);

        assert!(
            cfg.apply_env(|k| (k == "LAB_NODE_UPDATE_SOURCE").then(|| "github".into()))
                .is_err()
        );
        assert!(
            cfg.apply_env(|k| (k == "LAB_NODE_UPDATE_SOURCE").then(|| "s3".into()))
                .is_err()
        );
    }
}
