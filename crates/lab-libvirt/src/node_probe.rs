//! Linux KVM worker-node adapters for `lab-node-worker`'s `NodeClient`.
//!
//! Provides:
//! - [`GatedLibvirtProvider`]: ADR-0003 startup gating wrapper that refuses all hypervisor RPCs
//!   until `Welcome` delivers the authoritative `labd_instance_id`.
//! - [`LibvirtWelcomeHooks`]: [`lab_node_proto::NodeHooks`] implementation that binds
//!   [`GatedLibvirtProvider`] on `Welcome` and updates effective memory reservation.
//! - [`LinuxNodeMetricsProbe`]: [`lab_node_proto::NodeMetricsProbe`] sampling hostname,
//!   `/proc/meminfo` RAM, CPU threads, `rustix::fs::statvfs` disk space, cached image SHA-256s
//!   in `<data_dir>/cache/sha256/`, and dynamic [`NodeCapabilities`] (including real
//!   `/proc/self/status` `CapEff` `CAP_NET_ADMIN` detection for `net_slow_tc`).
//! - [`LibvirtConsoleDialer`]: SSRF-safe [`lab_node_proto::ConsoleDialer`] enforcing ADR-0003
//!   [`crate::guard::ensure_access`] (`Access::Use`) before resolving and dialing the domain's
//!   authoritative local VNC/SPICE loopback port or live guest IP (`3389`/`22`).

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::procfs::parse_meminfo;
use lab_core::{
    ArchiveProvider, BatteryConfig, BatteryProvider, CdromSlot, CloneSpec, ConsoleEndpoint,
    ConsoleProtocol, CreateSpec, CuaProvider, DiscoveredMachine, DisplayGeometry, DomainSample,
    ExecOutput, GuestActRequest, GuestActResponse, GuestProvider, HostWifiAdapter, KeyChordStep,
    LabError, LabResult, MachineExport, MachineOpsProvider, MachineState, MachineWifiAttachment,
    MediaProvider, MouseStep, NetworkPlan, NetworkProvider, NicInfo, NodeCapabilities,
    NodeCapacity, ProgressFn, Provider, ProviderKind, Resources, Snapshot, SnapshotProvider,
    ThermalConfig, ThermalProvider, WifiProvider,
};
use lab_node_proto::protocol::RpcError;
use lab_node_proto::{ConsoleDialer, NodeHooks, NodeMetricsProbe, WelcomeInfo};
use tokio::net::TcpStream;

use crate::host_metrics::{LinuxHostPerfSample, LinuxPerfSampler};
use crate::inspect::{self, DomainFacts};
use crate::{LibvirtConfig, LibvirtProvider};

/// Linux `CAP_NET_ADMIN` capability bit index (`<linux/capability.h>`).
const CAP_NET_ADMIN_BIT: u32 = 12;

/// Timeout when dialing a local graphics listener or guest console port.
const CONSOLE_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Parse `/proc/self/status` text and report whether `CapEff` includes `CAP_NET_ADMIN` (bit 12).
pub fn parse_cap_net_admin(proc_status: &str) -> bool {
    proc_status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        .is_some_and(|caps| caps & (1u64 << CAP_NET_ADMIN_BIT) != 0)
}

/// Probe the current process's `/proc/self/status` for effective `CAP_NET_ADMIN`.
pub fn has_cap_net_admin() -> bool {
    std::fs::read_to_string("/proc/self/status").is_ok_and(|text| parse_cap_net_admin(&text))
}

/// Probe `(total_gib, free_gib)` on the filesystem backing `path` via `rustix::fs::statvfs`.
///
/// Walks up ancestors when `path` does not yet exist (`ENOENT`).
pub fn probe_disk_gib(path: &Path) -> Option<(u64, u64)> {
    lab_node_proto::fsutil::probe_disk_gib(path)
}

/// Scan `<data_dir>/cache/sha256/` for complete cached image artifacts and return sorted unique
/// lowercase 64-character SHA-256 digests.
///
/// Incomplete `.part` / `.tmp` files, subdirectories, symlinks, and non-SHA-256 filenames are
/// ignored.
pub fn scan_cached_sha256s(data_dir: &Path) -> Vec<String> {
    let cache_dir = data_dir.join("cache").join("sha256");
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return Vec::new();
    };
    let mut digests = BTreeSet::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("part" | "tmp")
        ) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(hex) = lab_node_proto::normalize_sha256(stem) {
            digests.insert(hex);
        }
    }
    digests.into_iter().collect()
}

/// Read the Linux host's hostname from `/proc/sys/kernel/hostname` (falling back to
/// `/etc/hostname`, then `"kvm-node"`).
pub fn read_hostname() -> String {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(raw) = std::fs::read_to_string(path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "kvm-node".to_owned()
}

/// Extract an authoritative loopback graphics listener (`127.0.0.1` / `::1`) and optional
/// password for `protocol` (`Vnc` or `Spice`) from parsed libvirt domain facts.
///
/// Refuses any non-loopback listen address to preserve the zero-SSRF invariant.
pub(crate) fn extract_loopback_graphics_endpoint(
    backend_ref: &str,
    facts: &DomainFacts,
    protocol: ConsoleProtocol,
) -> LabResult<(SocketAddr, Option<String>)> {
    let ep = inspect::graphics_endpoints(facts)
        .into_iter()
        .find(|e| e.protocol == protocol)
        .ok_or_else(|| {
            LabError::conflict(
                format!("'{backend_ref}' has no active {protocol:?} graphics listener"),
                Some("Ensure the machine is running with a local graphics device."),
            )
        })?;
    let ip: IpAddr = ep.host.parse().map_err(|_| {
        LabError::invalid(
            format!("libvirt reported non-IP {protocol:?} host {:?}", ep.host),
            None,
        )
    })?;
    if !ip.is_loopback() {
        return Err(LabError::invalid(
            format!(
                "refusing non-loopback {protocol:?} graphics address {} for '{backend_ref}'",
                ep.host
            ),
            Some("Configure the VM graphics device to listen on 127.0.0.1 or ::1."),
        ));
    }
    Ok((SocketAddr::new(ip, ep.port), ep.password))
}

/// Resolve the authoritative console TCP socket address from parsed libvirt domain facts and
/// optional live guest IP without accepting any untrusted address from the controller.
///
/// - `Vnc` / `Spice`: requires an active host-loopback graphics port; non-loopback listen
///   addresses are refused to prevent SSRF.
/// - `Rdp` (`3389`) / `Ssh` (`22`): requires a live guest IP; loopback, link-local (metadata),
///   unspecified, and multicast addresses are refused.
pub fn resolve_console_target(
    backend_ref: &str,
    facts: &DomainFacts,
    guest_ip: Option<&str>,
    protocol: ConsoleProtocol,
) -> LabResult<SocketAddr> {
    match protocol {
        ConsoleProtocol::Vnc | ConsoleProtocol::Spice => {
            let (addr, _) = extract_loopback_graphics_endpoint(backend_ref, facts, protocol)?;
            Ok(addr)
        }
        ConsoleProtocol::Rdp | ConsoleProtocol::Ssh => {
            let port = if protocol == ConsoleProtocol::Rdp {
                3389
            } else {
                22
            };
            let raw_ip = guest_ip.ok_or_else(|| {
                LabError::conflict(
                    format!("'{backend_ref}' has no known guest IP address for {protocol:?}"),
                    Some("Wait for the guest OS network/agent to come up, or use VNC."),
                )
            })?;
            let ip: IpAddr = raw_ip.trim().parse().map_err(|_| {
                LabError::invalid(
                    format!("libvirt reported invalid guest IP {raw_ip:?} for '{backend_ref}'"),
                    None,
                )
            })?;
            if lab_node_proto::is_disallowed_guest_ip(ip) {
                return Err(LabError::invalid(
                    format!("refusing disallowed guest IP {ip} for '{backend_ref}'"),
                    None,
                ));
            }
            Ok(SocketAddr::new(ip, port))
        }
        ConsoleProtocol::Webrtc => Err(LabError::unsupported(
            "WebRTC TCP console dialing on libvirt worker",
        )),
    }
}

/// ADR-0003 startup gating wrapper around [`LibvirtProvider`].
///
/// `lab-node` constructs this wrapper before connecting to `labd` so `Hello` can report
/// `ProviderKind::Libvirt`, while refusing every hypervisor RPC until [`Self::bind_instance`]
/// initializes the underlying [`LibvirtProvider`] with the exact `labd_instance_id` received in
/// `Welcome`.
pub struct GatedLibvirtProvider {
    uri: String,
    base_config: LibvirtConfig,
    inner: RwLock<Option<Arc<LibvirtProvider>>>,
    bind_lock: tokio::sync::Mutex<()>,
}

impl GatedLibvirtProvider {
    /// Create an initially unbound [`GatedLibvirtProvider`].
    ///
    /// All hypervisor calls fail until [`Self::bind_instance`] succeeds.
    pub fn new(uri: impl Into<String>, base_config: LibvirtConfig) -> Self {
        Self {
            uri: uri.into(),
            base_config,
            inner: RwLock::new(None),
            bind_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Initialize (or re-bind if `labd_instance_id` changed) the underlying [`LibvirtProvider`]
    /// using the authoritative `labd_instance_id` delivered by `Welcome`.
    pub async fn bind_instance(&self, labd_instance_id: &str) -> LabResult<()> {
        let trimmed = labd_instance_id.trim();
        if trimmed.is_empty() {
            return Err(LabError::invalid(
                "Welcome.labd_instance_id must not be empty",
                Some("Controller must supply a non-empty ADR-0003 instance id."),
            ));
        }
        let _bind_guard = self.bind_lock.lock().await;
        {
            let guard = self
                .inner
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.as_ref()
                && existing.config().instance_id == trimmed
            {
                return Ok(());
            }
        }
        let mut cfg = self.base_config.clone();
        cfg.instance_id = trimmed.to_owned();
        let provider = Arc::new(LibvirtProvider::connect(&self.uri, cfg).await?);
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(provider);
        Ok(())
    }

    /// Directly bind an already-connected [`LibvirtProvider`] (primarily for tests).
    pub fn bind_existing(&self, provider: Arc<LibvirtProvider>) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(provider);
    }

    /// Clear any active [`LibvirtProvider`] binding, re-engaging the startup gate.
    pub fn unbind(&self) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
    }

    /// Whether a `labd_instance_id`-bound [`LibvirtProvider`] is currently active.
    pub fn is_ready(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Currently bound `labd_instance_id`, if initialized.
    pub fn instance_id(&self) -> Option<String> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|p| p.config().instance_id.clone())
    }

    /// Return the active [`LibvirtProvider`] or fail with an ADR-0003 startup-gating error.
    pub fn require_ready(&self) -> LabResult<Arc<LibvirtProvider>> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                LabError::conflict(
                    "libvirt provider is not initialized: awaiting Welcome.labd_instance_id",
                    Some("Hypervisor RPCs are gated until the controller Welcome handshake completes."),
                )
            })
    }

    /// Return host paths of all ISOs currently attached to any domain's CD-ROM drives once
    /// connected (or an empty list before `Welcome` initializes the provider).
    pub fn attached_media_paths(&self) -> Vec<PathBuf> {
        match self.require_ready() {
            Ok(p) => p.attached_media_paths(),
            Err(_) => Vec::new(),
        }
    }
}

/// Generates an `#[async_trait]` forwarding implementation for [`GatedLibvirtProvider`]
/// where every async method checks `self.require_ready()?` before delegating to [`LibvirtProvider`].
macro_rules! gate_async_impl {
    (
        impl $trait:ident for GatedLibvirtProvider {
            $( sync { $( $sync_item:item )* } )?
            $( fn $name:ident ( &self $(, $arg:ident : $ty:ty )* $(,)? ) -> $ret:ty ; )*
        }
    ) => {
        #[async_trait]
        impl $trait for GatedLibvirtProvider {
            $( $( $sync_item )* )?
            $(
                async fn $name(&self $(, $arg: $ty )*) -> $ret {
                    self.require_ready()?.$name($($arg),*).await
                }
            )*
        }
    };
}

gate_async_impl! {
    impl Provider for GatedLibvirtProvider {
        sync {
            fn kind(&self) -> ProviderKind { ProviderKind::Libvirt }
            fn as_snapshots(&self) -> Option<&dyn SnapshotProvider> { Some(self) }
            fn as_machine_ops(&self) -> Option<&dyn MachineOpsProvider> { Some(self) }
            fn as_guest(&self) -> Option<&dyn GuestProvider> { Some(self) }
            fn as_cua(&self) -> Option<&dyn CuaProvider> { Some(self) }
            fn as_archive(&self) -> Option<&dyn ArchiveProvider> { Some(self) }
            fn as_network(&self) -> Option<&dyn NetworkProvider> { Some(self) }
            fn as_media(&self) -> Option<&dyn MediaProvider> { Some(self) }
            fn as_thermal(&self) -> Option<&dyn ThermalProvider> { Some(self) }
            fn as_battery(&self) -> Option<&dyn BatteryProvider> { Some(self) }
            fn as_wifi(&self) -> Option<&dyn WifiProvider> { Some(self) }
        }
        fn list(&self) -> LabResult<Vec<DiscoveredMachine>>;
        fn state(&self, backend_ref: &str) -> LabResult<MachineState>;
        fn create(&self, spec: &CreateSpec) -> LabResult<String>;
        fn start(&self, backend_ref: &str) -> LabResult<()>;
        fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()>;
        fn reboot(&self, backend_ref: &str) -> LabResult<()>;
        fn delete(&self, backend_ref: &str) -> LabResult<()>;
        fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>>;
        fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>>;
        fn claim(&self, backend_ref: &str) -> LabResult<()>;
        fn domain_stats(&self) -> LabResult<HashMap<String, DomainSample>>;
    }
}

gate_async_impl! {
    impl SnapshotProvider for GatedLibvirtProvider {
        fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>>;
        fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()>;
        fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()>;
        fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()>;
    }
}

gate_async_impl! {
    impl MachineOpsProvider for GatedLibvirtProvider {
        fn hibernate(&self, backend_ref: &str) -> LabResult<()>;
        fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()>;
        fn clone_machine(&self, spec: &CloneSpec, progress: ProgressFn<'_>) -> LabResult<String>;
    }
}

gate_async_impl! {
    impl GuestProvider for GatedLibvirtProvider {
        fn guest_ping(&self, backend_ref: &str) -> LabResult<bool>;
        fn sync_time(&self, backend_ref: &str) -> LabResult<()>;
        fn exec(&self, backend_ref: &str, program: &str, args: &[String], timeout: Option<Duration>) -> LabResult<ExecOutput>;
        fn push_file(&self, backend_ref: &str, local: &Path, guest_path: &str) -> LabResult<u64>;
        fn pull_file(&self, backend_ref: &str, guest_path: &str, local: &Path) -> LabResult<u64>;
    }
}

gate_async_impl! {
    impl CuaProvider for GatedLibvirtProvider {
        fn screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>>;
        fn send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()>;
        fn send_key_sequence(&self, backend_ref: &str, steps: &[KeyChordStep], default_delay_ms: u32) -> LabResult<()>;
        fn send_mouse_sequence(&self, backend_ref: &str, steps: &[MouseStep]) -> LabResult<()>;
        fn display_geometry(&self, backend_ref: &str) -> LabResult<DisplayGeometry>;
        fn release_all_inputs(&self, backend_ref: &str) -> LabResult<()>;
        fn execute_guest_act(&self, backend_ref: &str, req: &GuestActRequest) -> LabResult<GuestActResponse>;
    }
}

gate_async_impl! {
    impl ArchiveProvider for GatedLibvirtProvider {
        fn export_size(&self, backend_ref: &str) -> LabResult<u64>;
        fn export(&self, backend_ref: &str, dest: &Path, progress: ProgressFn<'_>) -> LabResult<MachineExport>;
        fn remove_exported(&self, backend_ref: &str) -> LabResult<()>;
        fn import_export(&self, src: &Path, export: &MachineExport, base_image: Option<&str>, progress: ProgressFn<'_>) -> LabResult<String>;
        fn discard_export(&self, export: &MachineExport) -> LabResult<()>;
        fn flatten_disk(&self, backend_ref: &str, dest: &Path, progress: ProgressFn<'_>) -> LabResult<u64>;
    }
}

gate_async_impl! {
    impl NetworkProvider for GatedLibvirtProvider {
        fn nic(&self, backend_ref: &str) -> LabResult<NicInfo>;
        fn apply_network(&self, backend_ref: &str, plan: &NetworkPlan) -> LabResult<NicInfo>;
    }
}

gate_async_impl! {
    impl MediaProvider for GatedLibvirtProvider {
        fn list_media(&self, backend_ref: &str) -> LabResult<Vec<CdromSlot>>;
        fn attach_media(&self, backend_ref: &str, iso_path: &str, target_dev: Option<&str>) -> LabResult<CdromSlot>;
        fn eject_media(&self, backend_ref: &str, target_dev: Option<&str>) -> LabResult<CdromSlot>;
    }
}

gate_async_impl! {
    impl ThermalProvider for GatedLibvirtProvider {
        fn thermal_state(&self, backend_ref: &str) -> LabResult<(bool, Option<ThermalConfig>)>;
        fn apply_thermal(&self, backend_ref: &str, config: &ThermalConfig) -> LabResult<bool>;
    }
}

gate_async_impl! {
    impl BatteryProvider for GatedLibvirtProvider {
        fn battery_state(&self, backend_ref: &str) -> LabResult<(bool, Option<BatteryConfig>)>;
        fn apply_battery(&self, backend_ref: &str, config: &BatteryConfig) -> LabResult<bool>;
    }
}

gate_async_impl! {
    impl WifiProvider for GatedLibvirtProvider {
        fn list_wifi_adapters(&self) -> LabResult<Vec<HostWifiAdapter>>;
        fn wifi_state(&self, backend_ref: &str) -> LabResult<Option<MachineWifiAttachment>>;
        fn attach_wifi(
            &self,
            backend_ref: &str,
            adapter_id: &str,
            expected_vendor_id: Option<&str>,
            expected_product_id: Option<&str>,
        ) -> LabResult<MachineWifiAttachment>;
        fn detach_wifi(&self, backend_ref: &str) -> LabResult<()>;
    }
}

/// [`NodeMetricsProbe`] implementation for Linux KVM/libvirt worker nodes.
pub struct LinuxNodeMetricsProbe {
    data_dir: PathBuf,
    effective_memory_reserve_mib: AtomicU64,
    tc_command: Vec<String>,
    provider: Option<Arc<GatedLibvirtProvider>>,
    perf: Arc<LinuxPerfSampler>,
}

impl LinuxNodeMetricsProbe {
    /// Construct a new [`LinuxNodeMetricsProbe`] rooted at `data_dir`.
    pub fn new(data_dir: impl Into<PathBuf>, memory_reserve_mib: u64) -> Self {
        Self {
            data_dir: data_dir.into(),
            effective_memory_reserve_mib: AtomicU64::new(memory_reserve_mib),
            tc_command: vec!["tc".into()],
            provider: None,
            perf: Arc::new(LinuxPerfSampler::new()),
        }
    }

    /// Attach a [`GatedLibvirtProvider`] so `running_vms` reflects live libvirt domains once bound.
    #[must_use]
    pub fn with_provider(mut self, provider: Arc<GatedLibvirtProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Configure a custom `tc` command prefix (matches [`LibvirtConfig::tc_command`]).
    #[must_use]
    pub fn with_tc_command(mut self, tc_command: Vec<String>) -> Self {
        if !tc_command.is_empty() {
            self.tc_command = tc_command;
        }
        self
    }

    /// Apply the controller-supplied authoritative `memory_reserve_mib` from `Welcome`.
    pub fn update_memory_reserve_mib(&self, server_override_mib: u64) {
        self.effective_memory_reserve_mib
            .store(server_override_mib, Ordering::Relaxed);
    }

    /// Current effective memory reservation in MiB.
    pub fn effective_memory_reserve_mib(&self) -> u64 {
        self.effective_memory_reserve_mib.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl NodeMetricsProbe for LinuxNodeMetricsProbe {
    async fn sample_capacity(&self, effective_max_vms: Option<u32>) -> NodeCapacity {
        let data_dir = self.data_dir.clone();
        let perf = Arc::clone(&self.perf);
        let (
            hostname,
            mem_total_mib,
            mem_avail_mib,
            disk_total_gib,
            disk_free_gib,
            cached_images,
            perf_sample,
        ) = tokio::task::spawn_blocking(move || {
            let hostname = read_hostname();
            let (mem_total, mem_avail) = std::fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|t| parse_meminfo(&t))
                .map_or((0, 0), |m| (m.total_mib(), m.available_mib()));
            let (disk_total, disk_free) = probe_disk_gib(&data_dir).unwrap_or((0, 0));
            let cached = scan_cached_sha256s(&data_dir);
            let perf_sample = perf.sample_blocking(&data_dir);
            (
                hostname,
                mem_total,
                mem_avail,
                disk_total,
                disk_free,
                cached,
                perf_sample,
            )
        })
        .await
        .unwrap_or_else(|_| {
            (
                "kvm-node".into(),
                0,
                0,
                0,
                0,
                Vec::new(),
                LinuxHostPerfSample::default(),
            )
        });

        let cpu_threads = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
        let (running_vms, wifi_adapters) =
            if let Some(p) = self.provider.as_ref().and_then(|p| p.require_ready().ok()) {
                let running = p.list().await.map_or(0, |vms| {
                    vms.iter()
                        .filter(|m| m.state == MachineState::Running)
                        .count() as u32
                });
                let adapters = p.list_wifi_adapters().await.unwrap_or_default();
                (running, adapters)
            } else {
                let adapters =
                    tokio::task::spawn_blocking(crate::wifi::discover_host_usb_wifi_adapters_sysfs)
                        .await
                        .unwrap_or_default();
                (0, adapters)
            };

        NodeCapacity {
            hostname,
            memory_total_mib: mem_total_mib,
            memory_available_mib: mem_avail_mib,
            memory_reserved_mib: self.effective_memory_reserve_mib(),
            disk_total_gib,
            disk_free_gib,
            cpu_threads,
            max_vms: effective_max_vms.unwrap_or(0),
            running_vms,
            cached_images,
            cpu_usage_pct: perf_sample.cpu_usage_pct,
            load_avg_1m: perf_sample.load_avg_1m,
            load_avg_5m: perf_sample.load_avg_5m,
            load_avg_15m: perf_sample.load_avg_15m,
            swap_total_mib: perf_sample.swap_total_mib,
            swap_used_mib: perf_sample.swap_used_mib,
            io_pressure_pct: perf_sample.io_pressure_pct,
            mem_pressure_pct: perf_sample.mem_pressure_pct,
            disk_read_bytes_per_sec: perf_sample.disk_read_bytes_per_sec,
            disk_write_bytes_per_sec: perf_sample.disk_write_bytes_per_sec,
            net_rx_bytes_per_sec: perf_sample.net_rx_bytes_per_sec,
            net_tx_bytes_per_sec: perf_sample.net_tx_bytes_per_sec,
            cache_used_bytes: Some(perf_sample.cache_used_bytes),
            wifi_adapters,
        }
    }

    async fn probe_capabilities(&self) -> NodeCapabilities {
        let custom_tc = self.tc_command.as_slice() != ["tc"];
        let net_slow_tc = custom_tc || has_cap_net_admin();
        NodeCapabilities {
            live_snapshots: true,
            hibernate: true,
            send_key: true,
            send_mouse: true,
            net_offline: true,
            net_isolated: true,
            net_slow_tc,
            flatten_disk: true,
            archive_export: true,
            domain_stats: true,
            cdrom_media: true,
            remote_update: false,
            thermal_sensors: true,
            battery_emulation: true,
            wifi_passthrough: true,
        }
    }
}

/// [`NodeHooks`] implementation enforcing the ADR-0003 `Welcome.labd_instance_id` startup gate
/// on Linux KVM workers before admitting any hypervisor RPCs.
pub struct LibvirtWelcomeHooks {
    provider: Arc<GatedLibvirtProvider>,
    metrics: Option<Arc<LinuxNodeMetricsProbe>>,
}

impl LibvirtWelcomeHooks {
    /// Create new [`LibvirtWelcomeHooks`] binding `provider` upon `Welcome`.
    pub fn new(
        provider: Arc<GatedLibvirtProvider>,
        metrics: Option<Arc<LinuxNodeMetricsProbe>>,
    ) -> Self {
        Self { provider, metrics }
    }
}

#[async_trait]
impl NodeHooks for LibvirtWelcomeHooks {
    async fn on_welcome(&self, welcome: &WelcomeInfo) -> Result<(), RpcError> {
        self.provider
            .bind_instance(&welcome.labd_instance_id)
            .await
            .map_err(RpcError::from)?;
        if let Some(metrics) = &self.metrics {
            metrics.update_memory_reserve_mib(welcome.memory_reserve_mib);
        }
        Ok(())
    }
}

/// SSRF-safe [`ConsoleDialer`] for Linux KVM workers.
///
/// Enforces ADR-0003 `guard::ensure_access(..., Access::Use)` via
/// [`LibvirtProvider::resolve_console_addr`] BEFORE resolving or dialing the local graphics
/// loopback port (`Vnc`/`Spice`) or live guest IP (`Rdp` `3389` / `Ssh` `22`).
pub struct LibvirtConsoleDialer {
    provider: Arc<GatedLibvirtProvider>,
}

impl LibvirtConsoleDialer {
    /// Construct a [`LibvirtConsoleDialer`] backed by `provider`.
    pub fn new(provider: Arc<GatedLibvirtProvider>) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl ConsoleDialer for LibvirtConsoleDialer {
    async fn dial_console(
        &self,
        backend_ref: &str,
        protocol: ConsoleProtocol,
    ) -> Result<TcpStream, RpcError> {
        let provider = self.provider.require_ready().map_err(RpcError::from)?;
        let addr = provider
            .resolve_console_addr(backend_ref, protocol)
            .await
            .map_err(RpcError::from)?;
        match tokio::time::timeout(CONSOLE_DIAL_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                Ok(stream)
            }
            Ok(Err(e)) => Err(RpcError::backend(
                format!("Couldn't connect to {protocol:?} console for '{backend_ref}': {e}"),
                None,
            )),
            Err(_) => Err(RpcError::timeout(
                format!("Timed out connecting to {protocol:?} console for '{backend_ref}'"),
                None,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::GraphicsFacts;

    #[test]
    fn cap_net_admin_parser_checks_bit_12() {
        // Bit 12 = 0x1000
        let with_cap = "Name:\tlab-node\nCapInh:\t0000000000000000\nCapEff:\t0000000000001000\n";
        let full_root = "CapEff:\t000001ffffffffff\n";
        let without_cap = "CapEff:\t0000000000000fff\n";
        let missing = "Name:\tlab-node\nPid:\t1234\n";

        assert!(parse_cap_net_admin(with_cap));
        assert!(parse_cap_net_admin(full_root));
        assert!(!parse_cap_net_admin(without_cap));
        assert!(!parse_cap_net_admin(missing));
    }

    #[test]
    fn scans_only_valid_complete_cached_sha256s() {
        let tmp = tempfile::tempdir().unwrap();
        let sha_dir = tmp.path().join("cache").join("sha256");
        std::fs::create_dir_all(&sha_dir).unwrap();

        let h1 = "a".repeat(64);
        let h2 = "0123456789abcdef".repeat(4);
        std::fs::write(sha_dir.join(format!("{h1}.qcow2")), b"img").unwrap();
        std::fs::write(sha_dir.join(format!("{h2}.iso")), b"iso").unwrap();
        // Ignored entries: in-progress part/tmp files, wrong length, non-hex, subdirs.
        std::fs::write(sha_dir.join(format!("{h1}.part")), b"partial").unwrap();
        std::fs::write(sha_dir.join(format!("{h2}.tmp")), b"tmp").unwrap();
        std::fs::write(sha_dir.join("not-a-sha.qcow2"), b"bad").unwrap();
        std::fs::write(sha_dir.join(format!("{}.qcow2", "z".repeat(64))), b"bad").unwrap();
        std::fs::create_dir(sha_dir.join(&h1)).unwrap();

        let found = scan_cached_sha256s(tmp.path());
        assert_eq!(found, vec![h2, h1]);
    }

    #[test]
    fn resolve_console_target_enforces_zero_ssrf() {
        let mut facts = DomainFacts {
            graphics: vec![
                GraphicsFacts {
                    kind: "vnc".into(),
                    port: Some(5901),
                    listen: Some("127.0.0.1".into()),
                    password: None,
                },
                GraphicsFacts {
                    kind: "spice".into(),
                    port: Some(5902),
                    listen: Some("10.0.0.5".into()),
                    password: None,
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            resolve_console_target("tl-vm", &facts, None, ConsoleProtocol::Vnc).unwrap(),
            "127.0.0.1:5901".parse().unwrap()
        );
        // Non-loopback SPICE address must be refused.
        let err =
            resolve_console_target("tl-vm", &facts, None, ConsoleProtocol::Spice).unwrap_err();
        assert_eq!(err.code(), "invalid");
        assert!(err.to_string().contains("non-loopback"), "{err}");

        // RDP -> 3389, SSH -> 22 from live guest IP.
        assert_eq!(
            resolve_console_target(
                "tl-vm",
                &facts,
                Some("192.168.122.42"),
                ConsoleProtocol::Rdp
            )
            .unwrap(),
            "192.168.122.42:3389".parse().unwrap()
        );
        assert_eq!(
            resolve_console_target(
                "tl-vm",
                &facts,
                Some("192.168.122.42"),
                ConsoleProtocol::Ssh
            )
            .unwrap(),
            "192.168.122.42:22".parse().unwrap()
        );

        // Cloud metadata / loopback guest IPs must be refused.
        for bad in ["127.0.0.1", "169.254.169.254", "0.0.0.0", "::1", "fe80::1"] {
            let e = resolve_console_target("tl-vm", &facts, Some(bad), ConsoleProtocol::Ssh)
                .unwrap_err();
            assert_eq!(e.code(), "invalid", "expected refusal for {bad}, got {e}");
        }

        // Wildcard 0.0.0.0 in libvirt graphics maps to 127.0.0.1 via inspect::graphics_endpoints.
        facts.graphics[1].listen = Some("0.0.0.0".into());
        assert_eq!(
            resolve_console_target("tl-vm", &facts, None, ConsoleProtocol::Spice).unwrap(),
            "127.0.0.1:5902".parse().unwrap()
        );
    }

    #[tokio::test]
    async fn gated_provider_refuses_rpcs_before_welcome_and_accepts_after_bind() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = LibvirtConfig::new(tmp.path().join("machines"));
        let gated = Arc::new(GatedLibvirtProvider::new("test:///default", cfg));

        assert!(!gated.is_ready());
        assert_eq!(gated.kind(), ProviderKind::Libvirt);
        let err = gated.list().await.unwrap_err();
        assert_eq!(err.code(), "conflict");
        assert!(err.to_string().contains("Welcome.labd_instance_id"));

        // New CUA RPCs are also gated before Welcome.
        assert_eq!(
            gated
                .send_key_sequence("tl-vm", &[KeyChordStep::press(vec![28])], 0)
                .await
                .unwrap_err()
                .code(),
            "conflict"
        );
        assert_eq!(
            gated
                .send_mouse_sequence("tl-vm", &[])
                .await
                .unwrap_err()
                .code(),
            "conflict"
        );
        assert_eq!(
            gated.display_geometry("tl-vm").await.unwrap_err().code(),
            "conflict"
        );
        assert_eq!(
            gated.release_all_inputs("tl-vm").await.unwrap_err().code(),
            "conflict"
        );
        assert_eq!(
            gated
                .execute_guest_act("tl-vm", &GuestActRequest::default())
                .await
                .unwrap_err()
                .code(),
            "conflict"
        );
        // MediaProvider RPCs are also gated before Welcome.
        assert_eq!(
            gated.list_media("tl-vm").await.unwrap_err().code(),
            "conflict"
        );
        assert_eq!(
            gated
                .attach_media("tl-vm", "/tmp/a.iso", None)
                .await
                .unwrap_err()
                .code(),
            "conflict"
        );
        assert_eq!(
            gated.eject_media("tl-vm", None).await.unwrap_err().code(),
            "conflict"
        );
        // BatteryProvider RPCs are also gated before Welcome.
        assert!(gated.as_battery().is_some());
        assert_eq!(
            gated.battery_state("tl-vm").await.unwrap_err().code(),
            "conflict"
        );
        assert_eq!(
            gated
                .apply_battery("tl-vm", &BatteryConfig::default_enabled())
                .await
                .unwrap_err()
                .code(),
            "conflict"
        );
        assert!(gated.attached_media_paths().is_empty());

        // Dialer also refuses before Welcome.
        let dialer = LibvirtConsoleDialer::new(gated.clone());
        let derr = dialer
            .dial_console("test", ConsoleProtocol::Vnc)
            .await
            .unwrap_err();
        assert!(derr.message.contains("Welcome.labd_instance_id"));

        // Welcome hook rejects empty instance_id.
        let metrics =
            Arc::new(LinuxNodeMetricsProbe::new(tmp.path(), 4096).with_provider(gated.clone()));
        let hooks = LibvirtWelcomeHooks::new(gated.clone(), Some(metrics.clone()));
        let empty_welcome = WelcomeInfo {
            labd_instance_id: "   ".into(),
            effective_max_vms: None,
            memory_reserve_mib: 8192,
            artifact_chunk_bytes: 64 * 1024 * 1024,
            artifact_storage_origin: None,
        };
        assert!(hooks.on_welcome(&empty_welcome).await.is_err());
        assert!(!gated.is_ready());

        // Valid Welcome binds LibvirtProvider on test:///default and raises memory reserve.
        let welcome = WelcomeInfo {
            labd_instance_id: "inst-1234".into(),
            effective_max_vms: None,
            memory_reserve_mib: 8192,
            artifact_chunk_bytes: 64 * 1024 * 1024,
            artifact_storage_origin: None,
        };
        hooks.on_welcome(&welcome).await.unwrap();
        assert!(gated.is_ready());
        assert_eq!(gated.instance_id().as_deref(), Some("inst-1234"));
        assert_eq!(metrics.effective_memory_reserve_mib(), 8192);

        // Now libvirt calls succeed against test:///default!
        let vms = gated.list().await.unwrap();
        assert!(!vms.is_empty(), "test:///default has a default domain");

        // Capacity and capabilities probe work cleanly.
        let cap = metrics.sample_capacity(None).await;
        assert!(!cap.hostname.is_empty());
        assert!(cap.cpu_threads >= 1);
        assert_eq!(cap.memory_reserved_mib, 8192);
        assert!(cap.load_avg_1m.is_some());
        assert_eq!(cap.cache_used_bytes, Some(0));

        // Cache usage reflects files written under `<data_dir>/cache/sha256/`.
        let sha_dir = tmp.path().join("cache").join("sha256");
        std::fs::create_dir_all(&sha_dir).unwrap();
        std::fs::write(
            sha_dir.join(format!("{}.qcow2", "a".repeat(64))),
            [0u8; 4096],
        )
        .unwrap();
        let cap2 = metrics.sample_capacity(None).await;
        assert_eq!(cap2.cache_used_bytes, Some(4096));

        // Controller can lower memory_reserve_mib below both prior Welcome and local config.
        let lowered = WelcomeInfo {
            memory_reserve_mib: 2048,
            ..welcome
        };
        hooks.on_welcome(&lowered).await.unwrap();
        assert_eq!(metrics.effective_memory_reserve_mib(), 2048);
        assert_eq!(
            metrics.sample_capacity(None).await.memory_reserved_mib,
            2048
        );
        let caps = metrics.probe_capabilities().await;
        assert!(caps.live_snapshots);
        assert!(caps.hibernate);
        assert!(caps.send_key);
        assert!(caps.send_mouse);
        assert!(caps.net_offline);
        assert!(caps.net_isolated);
        assert!(caps.flatten_disk);
        assert!(caps.archive_export);
        assert!(caps.domain_stats);
        assert!(caps.cdrom_media);
        assert!(caps.thermal_sensors);
        assert!(caps.battery_emulation);
    }

    #[test]
    fn resolve_console_target_rejects_v4_mapped_v6_and_link_local_guest_ips() {
        let facts = DomainFacts::default();
        for bad in [
            "127.0.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0.0.0.0",
        ] {
            let err = resolve_console_target("tl-vm", &facts, Some(bad), ConsoleProtocol::Ssh)
                .unwrap_err();
            assert_eq!(err.code(), "invalid", "expected invalid for {bad}: {err}");
        }

        let ok = resolve_console_target(
            "tl-vm",
            &facts,
            Some("192.168.122.42"),
            ConsoleProtocol::Ssh,
        )
        .unwrap();
        assert_eq!(ok, "192.168.122.42:22".parse().unwrap());
    }
}
