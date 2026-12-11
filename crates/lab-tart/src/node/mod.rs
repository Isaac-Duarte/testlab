//! Remote macOS Tart node daemon modules: configuration, host capacity probing, Tart CLI
//! runner, and outbound WebSocket client.

pub mod client;
pub mod config;
pub mod metrics;
pub mod runner;

pub use client::{run_forever, run_session, run_session_with_timeouts};
pub use config::{DEFAULT_NODE_CONFIG_PATH, NetworkMode, NodeConfig, VncMode, normalize_ws_url};
pub use metrics::{
    HostMetrics, MacOsMetrics, parse_df_k_gib, parse_sysctl_u64, parse_vm_stat_available_bytes,
};
pub use runner::{
    RealTartRunner, SNAP_SEPARATOR, TartGetInfo, TartListEntry, TartRunner, is_snapshot_clone,
    is_vm_limit_error, parse_vnc_url_line, snap_vm_name, validate_safe_ident,
};
