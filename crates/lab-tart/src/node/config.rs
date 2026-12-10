//! Configuration for the `lab-tart-node` daemon (TOML file + `LAB_TART_*` env overrides).

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::protocol::MAX_MACOS_CONCURRENT_VMS;

/// Default config path checked by `lab-tart-node` when `--config` is omitted.
pub const DEFAULT_NODE_CONFIG_PATH: &str = "lab-tart-node.toml";

/// VNC server flag passed to `tart run --no-graphics`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VncMode {
    /// Apple Virtualization.framework hypervisor VNC (`--vnc-experimental`), standard RFB auth
    /// compatible with `guacd` and available from early boot.
    #[default]
    Experimental,
    /// macOS Screen Sharing VNC (`--vnc`).
    ScreenSharing,
}

impl VncMode {
    /// Exact CLI flag passed to `tart run`.
    pub const fn cli_flag(self) -> &'static str {
        match self {
            Self::Experimental => "--vnc-experimental",
            Self::ScreenSharing => "--vnc",
        }
    }
}

/// Network mode passed to `tart run`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    /// Default macOS `vmnet` shared NAT (avoids Tart #1323 stdout buffering with `--net-softnet`).
    #[default]
    Nat,
    /// Cirrus Labs `softnet` isolation mode (`--net-softnet`).
    Softnet,
}

/// Configuration for `lab-tart-node`.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeConfig {
    /// WebSocket URL of `labd`'s node endpoint, e.g. `wss://testlab.mrpete.dev/api/node/ws`.
    pub server_url: String,
    /// Stable node identifier matching `tart.node_id` in `labd.toml`.
    pub node_id: String,
    /// Human-readable display name shown in Testlab UI and `labctl nodes`.
    pub node_name: String,
    /// Raw node authentication token (`labnode_...`). Prefer `token_file` or `LAB_TART_TOKEN`.
    pub token: Option<String>,
    /// Path to a `0600` file containing the raw node token (`labnode_...`).
    pub token_file: Option<PathBuf>,
    /// Optional Cloudflare Access Service Token Client ID (`CF-Access-Client-Id`).
    pub cf_client_id: Option<String>,
    /// Optional Cloudflare Access Service Token Client Secret (`CF-Access-Client-Secret`).
    pub cf_client_secret: Option<String>,
    /// Optional path to a `0600` file containing the Cloudflare Access Client Secret.
    pub cf_client_secret_file: Option<PathBuf>,
    /// Maximum concurrent running macOS VMs allowed on this Mac (`1..=2`, default `1`).
    pub max_vms: u32,
    /// RAM held back for macOS and local apps on the Mac host, in MiB (default `16384`).
    pub memory_reserve_mib: u64,
    /// Default virtual display resolution applied via `tart set --display` (default `"1440x900"`).
    pub display: String,
    /// Which Tart VNC flag to use (`experimental` default, or `screen_sharing`).
    pub vnc_mode: VncMode,
    /// Virtual network mode (`nat` default, or `softnet`).
    pub network_mode: NetworkMode,
    /// Pass `--suspendable` to `tart run` so running macOS VMs can be hibernated via `tart suspend`
    /// (default `true`; set `false` as an escape hatch if a macOS/Tart release has issues with
    /// `--suspendable` + VirtioFS `--dir`).
    pub suspendable: bool,
    /// Path or binary name for the Tart CLI (default `"tart"`).
    pub tart_bin: String,
    /// Directory for node metadata sidecars, snapshot metadata, and VirtioFS transfer staging.
    pub data_dir: PathBuf,
    /// Optional OCI images to `tart pull` once on daemon startup (best-effort warm cache).
    pub pre_pull: Vec<String>,
}

impl fmt::Debug for NodeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeConfig")
            .field("server_url", &self.server_url)
            .field("node_id", &self.node_id)
            .field("node_name", &self.node_name)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("token_file", &self.token_file)
            .field("cf_client_id", &self.cf_client_id)
            .field(
                "cf_client_secret",
                &self.cf_client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("cf_client_secret_file", &self.cf_client_secret_file)
            .field("max_vms", &self.max_vms)
            .field("memory_reserve_mib", &self.memory_reserve_mib)
            .field("display", &self.display)
            .field("vnc_mode", &self.vnc_mode)
            .field("network_mode", &self.network_mode)
            .field("suspendable", &self.suspendable)
            .field("tart_bin", &self.tart_bin)
            .field("data_dir", &self.data_dir)
            .field("pre_pull", &self.pre_pull)
            .finish()
    }
}

impl Default for NodeConfig {
    fn default() -> Self {
        let data_dir = std::env::var_os("HOME").map(PathBuf::from).map_or_else(
            || PathBuf::from("/tmp/lab-tart-node"),
            |h| h.join(".local/share/lab-tart-node"),
        );
        Self {
            server_url: String::new(),
            node_id: "mac-node".into(),
            node_name: "Mac node".into(),
            token: None,
            token_file: None,
            cf_client_id: None,
            cf_client_secret: None,
            cf_client_secret_file: None,
            max_vms: 1,
            memory_reserve_mib: 16384,
            display: "1440x900".into(),
            vnc_mode: VncMode::Experimental,
            network_mode: NetworkMode::Nat,
            suspendable: true,
            tart_bin: "tart".into(),
            data_dir,
            pre_pull: Vec::new(),
        }
    }
}

impl NodeConfig {
    /// Load configuration from `path` (must exist when `explicit` is true) and apply `LAB_TART_*`
    /// environment overrides.
    pub fn load(path: &Path, explicit: bool) -> anyhow::Result<Self> {
        let mut cfg = match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text)
                .with_context(|| format!("invalid config file {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !explicit => Self::default(),
            Err(e) => {
                return Err(e).with_context(|| format!("can't read config {}", path.display()));
            }
        };
        cfg.apply_env(|k| std::env::var(k).ok())?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Parse TOML text into a [`NodeConfig`] without validating yet.
    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// Apply `LAB_TART_*` (and `CF_ACCESS_CLIENT_*` fallback) overrides using injectable `get`.
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) -> anyhow::Result<()> {
        let non_empty = |v: String| {
            let t = v.trim();
            (!t.is_empty()).then(|| t.to_owned())
        };
        if let Some(v) = get("LAB_TART_SERVER_URL").and_then(non_empty) {
            self.server_url = v;
        }
        if let Some(v) = get("LAB_TART_NODE_ID").and_then(non_empty) {
            self.node_id = v;
        }
        if let Some(v) = get("LAB_TART_NODE_NAME").and_then(non_empty) {
            self.node_name = v;
        }
        if let Some(v) = get("LAB_TART_TOKEN").and_then(non_empty) {
            self.token = Some(v);
        }
        if let Some(v) = get("LAB_TART_TOKEN_FILE").and_then(non_empty) {
            self.token_file = Some(PathBuf::from(v));
        }
        if let Some(v) = get("LAB_TART_CF_CLIENT_ID")
            .or_else(|| get("CF_ACCESS_CLIENT_ID"))
            .and_then(non_empty)
        {
            self.cf_client_id = Some(v);
        }
        if let Some(v) = get("LAB_TART_CF_CLIENT_SECRET")
            .or_else(|| get("CF_ACCESS_CLIENT_SECRET"))
            .and_then(non_empty)
        {
            self.cf_client_secret = Some(v);
        }
        if let Some(v) = get("LAB_TART_CF_CLIENT_SECRET_FILE").and_then(non_empty) {
            self.cf_client_secret_file = Some(PathBuf::from(v));
        }
        if let Some(v) = get("LAB_TART_MAX_VMS").and_then(non_empty) {
            self.max_vms = v
                .parse()
                .with_context(|| format!("LAB_TART_MAX_VMS={v:?} is not a valid u32"))?;
        }
        if let Some(v) = get("LAB_TART_MEMORY_RESERVE_MIB").and_then(non_empty) {
            self.memory_reserve_mib = v
                .parse()
                .with_context(|| format!("LAB_TART_MEMORY_RESERVE_MIB={v:?} is not a valid u64"))?;
        }
        if let Some(v) = get("LAB_TART_DISPLAY").and_then(non_empty) {
            self.display = v;
        }
        if let Some(v) = get("LAB_TART_VNC_MODE").and_then(non_empty) {
            self.vnc_mode = match v.to_ascii_lowercase().as_str() {
                "experimental" => VncMode::Experimental,
                "screen_sharing" | "screensharing" => VncMode::ScreenSharing,
                other => bail!(
                    "LAB_TART_VNC_MODE={other:?} is invalid (use 'experimental' or 'screen_sharing')"
                ),
            };
        }
        if let Some(v) = get("LAB_TART_NETWORK_MODE").and_then(non_empty) {
            self.network_mode = match v.to_ascii_lowercase().as_str() {
                "nat" => NetworkMode::Nat,
                "softnet" => NetworkMode::Softnet,
                other => {
                    bail!("LAB_TART_NETWORK_MODE={other:?} is invalid (use 'nat' or 'softnet')")
                }
            };
        }
        if let Some(v) = get("LAB_TART_SUSPENDABLE").and_then(non_empty) {
            self.suspendable = match v.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => true,
                "false" | "0" | "no" | "off" => false,
                other => {
                    bail!("LAB_TART_SUSPENDABLE={other:?} is invalid (use 'true' or 'false')")
                }
            };
        }
        if let Some(v) = get("LAB_TART_BIN").and_then(non_empty) {
            self.tart_bin = v;
        }
        if let Some(v) = get("LAB_TART_DATA_DIR").and_then(non_empty) {
            self.data_dir = PathBuf::from(v);
        }
        Ok(())
    }

    /// Validate all fields and normalize `server_url` (`https://host` -> `wss://host/api/node/ws`).
    pub fn validate(&mut self) -> anyhow::Result<()> {
        let url = normalize_ws_url(&self.server_url)?;
        self.server_url = url;
        let id = self.node_id.trim();
        if id.is_empty()
            || id.len() > 64
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        {
            bail!("node_id must be 1..=64 ASCII letters, digits, '.', '_' or '-' (got {id:?})");
        }
        self.node_id = id.to_owned();
        if !(1..=MAX_MACOS_CONCURRENT_VMS).contains(&self.max_vms) {
            bail!(
                "max_vms must be between 1 and {MAX_MACOS_CONCURRENT_VMS} (Apple Virtualization.framework limit; got {})",
                self.max_vms
            );
        }
        if !valid_display(&self.display) {
            bail!(
                "display must be WIDTHxHEIGHT (e.g. 1440x900), got {:?}",
                self.display
            );
        }
        if self.tart_bin.trim().is_empty() {
            bail!("tart_bin must not be empty");
        }
        Ok(())
    }

    /// Resolve the node bearer token from `token` or `token_file`.
    pub fn resolve_token(&self) -> anyhow::Result<Zeroizing<String>> {
        if let Some(t) = self
            .token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(Zeroizing::new(t.to_owned()));
        }
        if let Some(path) = &self.token_file {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("can't read token_file {}", path.display()))?;
            let t = raw.trim();
            if t.is_empty() {
                bail!("token_file {} is empty", path.display());
            }
            return Ok(Zeroizing::new(t.to_owned()));
        }
        bail!("node token is required: set `token_file` in config or `LAB_TART_TOKEN` in env");
    }

    /// Resolve the optional Cloudflare Access Service Token pair `(client_id, client_secret)`.
    pub fn resolve_cf_service_token(&self) -> anyhow::Result<Option<(String, Zeroizing<String>)>> {
        let id = self
            .cf_client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let secret = if let Some(s) = self
            .cf_client_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(Zeroizing::new(s.to_owned()))
        } else if let Some(path) = &self.cf_client_secret_file {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("can't read cf_client_secret_file {}", path.display()))?;
            let s = raw.trim();
            if s.is_empty() {
                bail!("cf_client_secret_file {} is empty", path.display());
            }
            Some(Zeroizing::new(s.to_owned()))
        } else {
            None
        };
        match (id, secret) {
            (Some(i), Some(s)) => Ok(Some((i, s))),
            (None, None) => Ok(None),
            (Some(_), None) => {
                bail!("cf_client_id is set without cf_client_secret / cf_client_secret_file")
            }
            (None, Some(_)) => bail!("cf_client_secret is set without cf_client_id"),
        }
    }
}

fn valid_display(raw: &str) -> bool {
    let Some((w, h)) = raw.trim().split_once('x') else {
        return false;
    };
    let Ok(w) = w.parse::<u32>() else {
        return false;
    };
    let Ok(h) = h.parse::<u32>() else {
        return false;
    };
    (640..=7680).contains(&w) && (480..=4320).contains(&h)
}

/// Normalize `https://testlab.mrpete.dev` or `wss://testlab.mrpete.dev/api/node/ws` into a
/// concrete WebSocket URL ending at `/api/node/ws` when no path is given.
pub fn normalize_ws_url(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("server_url is required (e.g. wss://testlab.mrpete.dev/api/node/ws)");
    }
    let converted = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("wss://") || trimmed.starts_with("ws://") {
        trimmed.to_owned()
    } else {
        bail!("server_url must start with wss://, ws://, https://, or http:// (got {trimmed:?})");
    };

    let after_scheme = converted.split_once("://").map_or("", |(_, rest)| rest);
    let (host_port, path) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, ""),
    };
    if host_port.trim().is_empty() {
        bail!("server_url has no host (got {trimmed:?})");
    }
    if path.is_empty() || path == "/" {
        let base = converted.trim_end_matches('/');
        Ok(format!("{base}/api/node/ws"))
    } else {
        Ok(converted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_urls_and_env_overrides() {
        let mut cfg = NodeConfig::from_toml(
            r#"
server_url = "https://testlab.mrpete.dev"
node_id = "mbp-1"
node_name = "Isaac MacBook Pro"
max_vms = 1
memory_reserve_mib = 20480
display = "1920x1080"
"#,
        )
        .unwrap();
        cfg.apply_env(|k| match k {
            "LAB_TART_TOKEN" => Some("labnode_12345678_secret".into()),
            "CF_ACCESS_CLIENT_ID" => Some("cid.access".into()),
            "CF_ACCESS_CLIENT_SECRET" => Some("csec".into()),
            _ => None,
        })
        .unwrap();
        cfg.validate().unwrap();

        assert_eq!(cfg.server_url, "wss://testlab.mrpete.dev/api/node/ws");
        assert_eq!(
            cfg.resolve_token().unwrap().as_str(),
            "labnode_12345678_secret"
        );
        let (cid, csec) = cfg.resolve_cf_service_token().unwrap().unwrap();
        assert_eq!(cid, "cid.access");
        assert_eq!(csec.as_str(), "csec");
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("labnode_12345678_secret"));
        assert!(!dbg.contains("csec"));
        assert!(cfg.suspendable);
    }

    #[test]
    fn suspendable_config_and_env_override() {
        let mut cfg = NodeConfig::from_toml(
            r#"
server_url = "wss://testlab.mrpete.dev/api/node/ws"
"#,
        )
        .unwrap();
        assert!(cfg.suspendable);

        cfg.apply_env(|k| match k {
            "LAB_TART_SUSPENDABLE" => Some("false".into()),
            _ => None,
        })
        .unwrap();
        assert!(!cfg.suspendable);

        cfg.apply_env(|k| match k {
            "LAB_TART_SUSPENDABLE" => Some("1".into()),
            _ => None,
        })
        .unwrap();
        assert!(cfg.suspendable);

        let err = cfg.apply_env(|k| match k {
            "LAB_TART_SUSPENDABLE" => Some("maybe".into()),
            _ => None,
        });
        assert!(err.is_err());
    }

    #[test]
    fn rejects_max_vms_above_apple_limit() {
        let mut cfg = NodeConfig::from_toml(
            r#"
server_url = "wss://testlab.mrpete.dev/api/node/ws"
max_vms = 3
"#,
        )
        .unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../lab-tart-node.example.toml");
        let mut cfg = NodeConfig::from_toml(text).unwrap();
        cfg.validate().unwrap();
    }
}
