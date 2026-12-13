//! Local macOS Tart runner configuration, host capacity probing, and Tart CLI orchestration.

pub mod config;
pub mod host_metrics;
pub mod metrics;
pub mod runner;

pub use config::{NetworkMode, NodeConfig, VncMode};
pub use metrics::{
    HostMetrics, MacOsMetrics, parse_sysctl_u64, parse_vm_stat_available_bytes, probe_disk_gib,
};
pub use runner::{
    Access, ProcessTartCli, RealTartRunner, SNAP_SEPARATOR, SupervisedRun, TartCli, TartGetInfo,
    TartListEntry, VmOwnership, ensure_tart_access, is_snapshot_clone, is_vm_limit_error,
    parse_vnc_url_line, snap_vm_name, validate_safe_ident,
};
