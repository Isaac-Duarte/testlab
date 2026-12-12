//! Local Tart runner configuration options shared with `lab-node-bin`.

use std::path::PathBuf;

use serde::Deserialize;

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

/// Local Tart runner configuration constructed by `lab-node` on Apple Silicon macOS.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeConfig {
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
}

/// Resolve Tart's VM home directory from `$TART_HOME`, falling back to `$HOME/.tart`,
/// ignoring empty environment variables.
pub(crate) fn resolve_tart_home_env() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("TART_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".tart"))
}

impl Default for NodeConfig {
    fn default() -> Self {
        let data_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .map_or_else(
                || PathBuf::from("/tmp/lab-node"),
                |h| h.join(".local/share/lab-node"),
            );
        Self {
            max_vms: 1,
            memory_reserve_mib: 16_384,
            display: "1440x900".into(),
            vnc_mode: VncMode::Experimental,
            network_mode: NetworkMode::Nat,
            suspendable: true,
            tart_bin: "tart".into(),
            data_dir,
        }
    }
}
