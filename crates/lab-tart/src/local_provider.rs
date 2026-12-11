//! Local Apple Silicon macOS Tart [`Provider`] + [`lab_node::client`] adapters.
//!
//! Reuses the existing [`TartRunner`] CLI orchestration and [`crate::node::MacOsMetrics`] host
//! prober in [`crate::node`] without duplicating subprocess logic:
//! - [`LocalTartProvider`]: implements [`lab_core::Provider`] directly over any
//!   `Arc<dyn TartRunner>` with ADR-0003 `labd_instance_id` gating.
//! - [`MacNodeMetricsProbe`]: implements [`lab_node::client::NodeMetricsProbe`] using
//!   [`HostMetrics`] / [`crate::node::MacOsMetrics`] (`rustix::fs::statvfs`).
//! - [`TartConsoleDialer`]: implements [`lab_node::client::ConsoleDialer`], verifying instance
//!   ownership before dialing the VM's authoritative loopback VNC port or live guest SSH IP.
//! - [`TartWelcomeHooks`]: implements [`lab_node::client::NodeHooks`] to bind `labd_instance_id`
//!   and `effective_max_vms` from `Welcome` and handle `EnsureImage` (`ImageRef::Oci`) pre-pulls.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    CloneSpec, ConsoleEndpoint, ConsoleProtocol, ConsoleScope, CreateSpec, DiscoveredMachine,
    ExecOutput, LabError, LabResult, MachineState, NodeCapabilities, NodeCapacity, ProgressFn,
    Provider, ProviderKind, Resources, Snapshot,
};
use lab_node::client::{ConsoleDialer, NodeHooks, NodeMetricsProbe, RpcContext, WelcomeInfo};
use lab_node::protocol::{ImageRef, RpcError as NodeRpcError};
use tokio::net::TcpStream;
use uuid::Uuid;

use crate::node::metrics::HostMetrics;
use crate::node::runner::{
    TartRunner, create_private_file, ensure_private_dir, validate_safe_ident,
};
use crate::protocol::{MAX_MACOS_CONCURRENT_VMS, RpcError as TartRpcError, RpcErrorCode};

const DEFAULT_STOP_TIMEOUT_SECS: u64 = 60;
const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 600;
const CONSOLE_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

fn tart_err_to_lab(err: TartRpcError) -> LabError {
    err.into_lab_error()
}

fn tart_err_to_node(err: TartRpcError) -> NodeRpcError {
    let hint = err.hint.as_deref();
    match err.code {
        RpcErrorCode::NotFound => NodeRpcError::not_found(err.message),
        RpcErrorCode::Invalid => NodeRpcError::invalid(err.message, hint),
        RpcErrorCode::Capacity => NodeRpcError::capacity(err.message, hint),
        RpcErrorCode::Conflict => NodeRpcError::conflict(err.message, hint),
        RpcErrorCode::Unsupported => NodeRpcError::unsupported(err.message, hint),
        RpcErrorCode::Backend => NodeRpcError::backend(err.message, hint),
        RpcErrorCode::Timeout => NodeRpcError::timeout(err.message, hint),
    }
}

/// Local [`Provider`] implementation backed directly by a local [`TartRunner`].
///
/// Enforces ADR-0003 startup gating: mutating and discovery operations require a non-empty
/// `labd_instance_id` bound via [`Self::bind_instance`] (or [`Self::with_instance_id`]).
pub struct LocalTartProvider {
    runner: Arc<dyn TartRunner>,
    instance_id: RwLock<Option<String>>,
    effective_max_vms: AtomicU32,
    stop_timeout_secs: u64,
    default_exec_timeout_secs: u64,
}

impl LocalTartProvider {
    /// Construct an initially unbound [`LocalTartProvider`] waiting for `Welcome.labd_instance_id`.
    pub fn new(runner: Arc<dyn TartRunner>, max_vms: u32) -> Self {
        Self {
            runner,
            instance_id: RwLock::new(None),
            effective_max_vms: AtomicU32::new(max_vms.clamp(1, MAX_MACOS_CONCURRENT_VMS)),
            stop_timeout_secs: DEFAULT_STOP_TIMEOUT_SECS,
            default_exec_timeout_secs: DEFAULT_EXEC_TIMEOUT_SECS,
        }
    }

    /// Construct a [`LocalTartProvider`] already bound to `labd_instance_id`.
    pub fn with_instance_id(
        runner: Arc<dyn TartRunner>,
        max_vms: u32,
        labd_instance_id: impl Into<String>,
    ) -> LabResult<Self> {
        let p = Self::new(runner, max_vms);
        p.bind_instance(&labd_instance_id.into())?;
        Ok(p)
    }

    /// Underlying [`TartRunner`].
    pub fn runner(&self) -> &Arc<dyn TartRunner> {
        &self.runner
    }

    /// Bind the authoritative `labd_instance_id` received from `Welcome`.
    pub fn bind_instance(&self, labd_instance_id: &str) -> LabResult<()> {
        let trimmed = labd_instance_id.trim();
        if trimmed.is_empty() {
            return Err(LabError::invalid(
                "Welcome.labd_instance_id must not be empty",
                Some("Controller must supply a non-empty ADR-0003 instance id."),
            ));
        }
        let mut guard = self
            .instance_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(trimmed.to_owned());
        Ok(())
    }

    /// Update the effective concurrent macOS VM cap (clamped to `1..=2`).
    pub fn set_effective_max_vms(&self, max_vms: u32) {
        self.effective_max_vms.store(
            max_vms.clamp(1, MAX_MACOS_CONCURRENT_VMS),
            Ordering::Relaxed,
        );
    }

    /// Effective concurrent macOS VM limit.
    pub fn effective_max_vms(&self) -> u32 {
        self.effective_max_vms.load(Ordering::Relaxed)
    }

    /// Bound `labd_instance_id`, if initialized.
    pub fn instance_id(&self) -> Option<String> {
        self.instance_id
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn require_instance_id(&self) -> LabResult<String> {
        self.instance_id().ok_or_else(|| {
            LabError::conflict(
                "Tart provider is not initialized: awaiting Welcome.labd_instance_id",
                Some("Hypervisor RPCs are gated until the controller Welcome handshake completes."),
            )
        })
    }

    /// Verify that `backend_ref` is a valid VM identifier visible to this `labd_instance_id`
    /// (rejecting foreign instances' VMs and nonexistent VMs before console dialing).
    pub async fn verify_instance_ownership(&self, backend_ref: &str) -> LabResult<()> {
        validate_safe_ident(backend_ref, "VM name").map_err(tart_err_to_lab)?;
        let instance_id = self.require_instance_id()?;
        let visible = self
            .runner
            .list(&instance_id)
            .await
            .map_err(tart_err_to_lab)?;
        if visible.iter().any(|m| m.backend_ref == backend_ref) {
            Ok(())
        } else {
            Err(LabError::invalid(
                format!(
                    "'{backend_ref}' is not accessible to this Testlab instance (missing or owned by another labd)"
                ),
                Some(
                    "Only VMs owned by this controller instance or unmanaged local VMs may be accessed.",
                ),
            ))
        }
    }
}

#[async_trait]
impl Provider for LocalTartProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Tart
    }

    async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
        let id = self.require_instance_id()?;
        self.runner.list(&id).await.map_err(tart_err_to_lab)
    }

    async fn state(&self, backend_ref: &str) -> LabResult<MachineState> {
        let _ = self.require_instance_id()?;
        self.runner
            .state(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
        let id = self.require_instance_id()?;
        self.runner.create(spec, &id).await.map_err(tart_err_to_lab)
    }

    async fn clone_machine(&self, spec: &CloneSpec, progress: ProgressFn<'_>) -> LabResult<String> {
        let id = self.require_instance_id()?;
        let created = self
            .runner
            .clone_machine(spec, &id)
            .await
            .map_err(tart_err_to_lab)?;
        progress(1.0);
        Ok(created)
    }

    async fn start(&self, backend_ref: &str) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.runner
            .start(backend_ref, self.effective_max_vms())
            .await
            .map_err(tart_err_to_lab)
    }

    async fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.runner
            .stop(backend_ref, force, self.stop_timeout_secs)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn hibernate(&self, backend_ref: &str) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.runner
            .hibernate(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn discard_saved_state(&self, backend_ref: &str) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.runner
            .discard_saved_state(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn reboot(&self, backend_ref: &str) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.runner
            .reboot(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn delete(&self, backend_ref: &str) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.runner
            .delete(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>> {
        let _ = self.require_instance_id()?;
        self.runner
            .snapshots(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.runner
            .snapshot(backend_ref, name, description)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.runner
            .revert(backend_ref, name)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.runner
            .delete_snapshot(backend_ref, name)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>> {
        let _ = self.require_instance_id()?;
        let mut out = Vec::new();
        let info = self
            .runner
            .console_info(backend_ref)
            .await
            .map_err(tart_err_to_lab)?;
        if info.available {
            let port = self
                .runner
                .vnc_endpoint(backend_ref)
                .await
                .map_or(5900, |a| a.port());
            out.push(ConsoleEndpoint {
                protocol: ConsoleProtocol::Vnc,
                scope: ConsoleScope::HostLoopback,
                host: "127.0.0.1".into(),
                port,
                password: info.password,
                username: None,
            });
        }
        if let Ok(Some(ip)) = self.runner.ip_address(backend_ref).await {
            out.push(ConsoleEndpoint {
                protocol: ConsoleProtocol::Ssh,
                scope: ConsoleScope::GuestNetwork,
                host: ip,
                port: 22,
                password: None,
                username: None,
            });
        }
        Ok(out)
    }

    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>> {
        let _ = self.require_instance_id()?;
        self.runner
            .ip_address(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn guest_ping(&self, backend_ref: &str) -> LabResult<bool> {
        let _ = self.require_instance_id()?;
        self.runner
            .guest_ping(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        timeout: Option<Duration>,
    ) -> LabResult<ExecOutput> {
        let _ = self.require_instance_id()?;
        let secs = timeout.map_or(self.default_exec_timeout_secs, |d| d.as_secs().max(1));
        self.runner
            .exec(backend_ref, program, args, secs)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn push_file(&self, backend_ref: &str, local: &Path, guest_path: &str) -> LabResult<u64> {
        let _ = self.require_instance_id()?;
        let stage_dir = self
            .runner
            .checked_staging_dir(backend_ref)
            .map_err(tart_err_to_lab)?;

        // If `local` is already inside the VM's VirtioFS staging dir, push directly.
        if local.parent() == Some(stage_dir.as_path()) {
            return self
                .runner
                .push_staged_file(backend_ref, local, guest_path)
                .await
                .map_err(tart_err_to_lab);
        }

        // Otherwise stage a private 0600 copy inside the VM's VirtioFS share directory so the
        // VirtioFS fast-path works seamlessly for large payloads.
        ensure_private_dir(&stage_dir)
            .await
            .map_err(tart_err_to_lab)?;
        let staged = stage_dir.join(format!("push-{}.tmp", Uuid::new_v4().simple()));
        let mut dst = create_private_file(&staged)
            .await
            .map_err(tart_err_to_lab)?;
        let copy_res: Result<(), std::io::Error> = async {
            let mut src = tokio::fs::File::open(local).await?;
            tokio::io::copy(&mut src, &mut dst).await?;
            tokio::io::AsyncWriteExt::flush(&mut dst).await?;
            Ok(())
        }
        .await;
        drop(dst);
        if let Err(e) = copy_res {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(LabError::backend(
                format!("couldn't stage file for Tart push: {e}"),
                None,
            ));
        }

        let res = self
            .runner
            .push_staged_file(backend_ref, &staged, guest_path)
            .await
            .map_err(tart_err_to_lab);
        let _ = tokio::fs::remove_file(&staged).await;
        res
    }

    async fn pull_file(&self, backend_ref: &str, guest_path: &str, local: &Path) -> LabResult<u64> {
        let _ = self.require_instance_id()?;
        let stage_dir = self
            .runner
            .checked_staging_dir(backend_ref)
            .map_err(tart_err_to_lab)?;

        if local.parent() == Some(stage_dir.as_path()) {
            return self
                .runner
                .pull_to_staged_file(backend_ref, guest_path, local)
                .await
                .map_err(tart_err_to_lab);
        }

        ensure_private_dir(&stage_dir)
            .await
            .map_err(tart_err_to_lab)?;
        let staged = stage_dir.join(format!("pull-{}.tmp", Uuid::new_v4().simple()));
        let bytes = match self
            .runner
            .pull_to_staged_file(backend_ref, guest_path, &staged)
            .await
        {
            Ok(n) => n,
            Err(e) => {
                let _ = tokio::fs::remove_file(&staged).await;
                return Err(tart_err_to_lab(e));
            }
        };

        let copy_res = if tokio::fs::rename(&staged, local).await.is_ok() {
            Ok(())
        } else {
            let res = tokio::fs::copy(&staged, local).await.map(|_| ());
            let _ = tokio::fs::remove_file(&staged).await;
            res
        };
        if let Err(e) = copy_res {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(LabError::backend(
                format!("couldn't move pulled Tart file to {}: {e}", local.display()),
                None,
            ));
        }
        Ok(bytes)
    }

    async fn screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>> {
        let _ = self.require_instance_id()?;
        self.runner
            .screenshot(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.runner
            .resize(backend_ref, resources)
            .await
            .map_err(tart_err_to_lab)
    }
}

/// [`NodeMetricsProbe`] adapter for Apple Silicon macOS Tart worker nodes.
///
/// Reuses [`HostMetrics`] / [`crate::node::MacOsMetrics`] (`rustix::fs::statvfs`) and
/// [`TartRunner`] (`running_vm_count`, `cached_oci_images`).
pub struct MacNodeMetricsProbe {
    runner: Arc<dyn TartRunner>,
    metrics: Arc<dyn HostMetrics>,
    default_max_vms: u32,
    suspendable: bool,
    memory_reserve_floor_mib: AtomicU64,
}

impl MacNodeMetricsProbe {
    /// Create a [`MacNodeMetricsProbe`] combining `runner` and `metrics`.
    pub fn new(
        runner: Arc<dyn TartRunner>,
        metrics: Arc<dyn HostMetrics>,
        default_max_vms: u32,
        suspendable: bool,
    ) -> Self {
        Self {
            runner,
            metrics,
            default_max_vms: default_max_vms.clamp(1, MAX_MACOS_CONCURRENT_VMS),
            suspendable,
            memory_reserve_floor_mib: AtomicU64::new(0),
        }
    }

    /// Apply a controller-supplied `memory_reserve_mib` floor from `Welcome`.
    pub fn update_memory_reserve_mib(&self, server_override_mib: u64) {
        self.memory_reserve_floor_mib
            .fetch_max(server_override_mib, Ordering::Relaxed);
    }
}

#[async_trait]
impl NodeMetricsProbe for MacNodeMetricsProbe {
    async fn sample_capacity(&self, effective_max_vms: Option<u32>) -> NodeCapacity {
        let max_vms = effective_max_vms
            .unwrap_or(self.default_max_vms)
            .clamp(1, MAX_MACOS_CONCURRENT_VMS);
        let running_vms = self.runner.running_vm_count().await;
        let cached_images = self.runner.cached_oci_images().await;
        let mut cap = self
            .metrics
            .sample(max_vms, running_vms, cached_images)
            .await;
        let floor = self.memory_reserve_floor_mib.load(Ordering::Relaxed);
        cap.memory_reserved_mib = cap.memory_reserved_mib.max(floor);
        cap
    }

    async fn probe_capabilities(&self) -> NodeCapabilities {
        NodeCapabilities {
            live_snapshots: false,
            hibernate: self.suspendable,
            send_key: false,
            send_mouse: false,
            net_offline: false,
            net_isolated: false,
            net_slow_tc: false,
            flatten_disk: false,
            archive_export: false,
            domain_stats: false,
        }
    }
}

/// [`NodeHooks`] implementation for macOS Tart workers: binds `labd_instance_id` and
/// `effective_max_vms` from `Welcome` and pre-pulls OCI images on `EnsureImage`.
pub struct TartWelcomeHooks {
    provider: Arc<LocalTartProvider>,
    metrics: Option<Arc<MacNodeMetricsProbe>>,
}

impl TartWelcomeHooks {
    /// Construct [`TartWelcomeHooks`] bound to `provider` and optional `metrics`.
    pub fn new(
        provider: Arc<LocalTartProvider>,
        metrics: Option<Arc<MacNodeMetricsProbe>>,
    ) -> Self {
        Self { provider, metrics }
    }
}

#[async_trait]
impl NodeHooks for TartWelcomeHooks {
    async fn on_welcome(&self, welcome: &WelcomeInfo) -> Result<(), NodeRpcError> {
        self.provider
            .bind_instance(&welcome.labd_instance_id)
            .map_err(NodeRpcError::from)?;
        if let Some(max_vms) = welcome.effective_max_vms {
            self.provider.set_effective_max_vms(max_vms);
        }
        if let Some(metrics) = &self.metrics {
            metrics.update_memory_reserve_mib(welcome.memory_reserve_mib);
        }
        Ok(())
    }

    async fn ensure_image(&self, image: &ImageRef, ctx: &RpcContext) -> Result<(), NodeRpcError> {
        match image {
            ImageRef::Oci { reference } => {
                ctx.log(format!("Pulling Tart OCI image {reference}")).await;
                self.provider
                    .runner()
                    .pre_pull(reference)
                    .await
                    .map_err(tart_err_to_node)?;
                ctx.progress(1.0).await;
                Ok(())
            }
            ImageRef::Artifact { .. } | ImageRef::LocalPath { .. } => {
                Err(NodeRpcError::unsupported(
                    "Non-OCI artifact images on Tart macOS node",
                    Some("Tart nodes run OCI macOS images."),
                ))
            }
        }
    }
}

/// SSRF-safe [`ConsoleDialer`] for Apple Silicon macOS Tart workers.
///
/// Verifies ADR-0003 instance ownership via [`LocalTartProvider::verify_instance_ownership`]
/// BEFORE resolving and dialing the VM's authoritative local loopback VNC port or live guest
/// SSH (`22`) address.
pub struct TartConsoleDialer {
    provider: Arc<LocalTartProvider>,
}

impl TartConsoleDialer {
    /// Create a [`TartConsoleDialer`] backed by `provider`.
    pub fn new(provider: Arc<LocalTartProvider>) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl ConsoleDialer for TartConsoleDialer {
    async fn dial_console(
        &self,
        backend_ref: &str,
        protocol: ConsoleProtocol,
    ) -> Result<TcpStream, NodeRpcError> {
        self.provider
            .verify_instance_ownership(backend_ref)
            .await
            .map_err(NodeRpcError::from)?;

        let addr = match protocol {
            ConsoleProtocol::Vnc => {
                let addr = self
                    .provider
                    .runner()
                    .vnc_endpoint(backend_ref)
                    .await
                    .map_err(tart_err_to_node)?;
                if !addr.ip().is_loopback() {
                    return Err(NodeRpcError::invalid(
                        format!(
                            "Refusing to dial non-loopback Tart VNC address {} for '{backend_ref}'",
                            addr.ip()
                        ),
                        None,
                    ));
                }
                addr
            }
            ConsoleProtocol::Ssh => {
                let raw = self
                    .provider
                    .runner()
                    .ip_address(backend_ref)
                    .await
                    .map_err(tart_err_to_node)?
                    .ok_or_else(|| {
                        NodeRpcError::conflict(
                            format!("'{backend_ref}' has no live guest IP address for SSH"),
                            Some("Wait for the macOS guest network to come up, or use VNC."),
                        )
                    })?;
                let ip: IpAddr = raw.trim().parse().map_err(|_| {
                    NodeRpcError::invalid(
                        format!("Tart reported non-IP guest address {raw:?} for '{backend_ref}'"),
                        None,
                    )
                })?;
                if is_disallowed_guest_ip(ip) {
                    return Err(NodeRpcError::invalid(
                        format!("Refusing disallowed guest SSH IP {ip} for '{backend_ref}'"),
                        None,
                    ));
                }
                SocketAddr::new(ip, 22)
            }
            ConsoleProtocol::Rdp | ConsoleProtocol::Spice | ConsoleProtocol::Webrtc => {
                return Err(NodeRpcError::unsupported(
                    format!("{protocol:?} console on Tart macOS node"),
                    Some("Use VNC or SSH for macOS VMs."),
                ));
            }
        };

        match tokio::time::timeout(CONSOLE_DIAL_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                Ok(stream)
            }
            Ok(Err(e)) => Err(NodeRpcError::backend(
                format!("Couldn't connect to Tart {protocol:?} console for '{backend_ref}': {e}"),
                None,
            )),
            Err(_) => Err(NodeRpcError::timeout(
                format!("Timed out connecting to Tart {protocol:?} console for '{backend_ref}'"),
                None,
            )),
        }
    }
}

fn is_disallowed_guest_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            let is_link_local = (v6.segments()[0] & 0xffc0) == 0xfe80;
            v6.is_loopback() || is_link_local || v6.is_unspecified() || v6.is_multicast()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use lab_core::{OsFamily, Ownership};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;
    use crate::protocol::ConsoleInfo;

    struct FakeTartRunner {
        stage_root: PathBuf,
        owned_instance: String,
        vnc_addr: Mutex<Option<SocketAddr>>,
        guest_ip: Mutex<Option<String>>,
        pulled: Mutex<Vec<String>>,
        last_start_max: AtomicU32,
    }

    impl FakeTartRunner {
        fn new(stage_root: PathBuf, owned_instance: &str) -> Self {
            Self {
                stage_root,
                owned_instance: owned_instance.to_owned(),
                vnc_addr: Mutex::new(None),
                guest_ip: Mutex::new(Some("192.168.64.5".into())),
                pulled: Mutex::new(Vec::new()),
                last_start_max: AtomicU32::new(0),
            }
        }
    }

    #[async_trait]
    impl TartRunner for FakeTartRunner {
        async fn list(
            &self,
            labd_instance_id: &str,
        ) -> Result<Vec<DiscoveredMachine>, TartRpcError> {
            if labd_instance_id != self.owned_instance {
                return Ok(Vec::new());
            }
            Ok(vec![DiscoveredMachine {
                backend_ref: "tl-mac-1".into(),
                state: MachineState::Running,
                resources: Resources {
                    vcpus: 4,
                    memory_mib: 8192,
                    disk_gib: 50,
                },
                os_hint: Some(OsFamily::MacOs),
                managed: true,
                ownership: Ownership::Ours,
                disk_used_bytes: Some(1024),
            }])
        }

        async fn cached_oci_images(&self) -> Vec<String> {
            vec!["ghcr.io/cirruslabs/macos-sequoia-base:latest".into()]
        }

        async fn running_vm_count(&self) -> u32 {
            1
        }

        async fn state(&self, _backend_ref: &str) -> Result<MachineState, TartRpcError> {
            Ok(MachineState::Running)
        }

        async fn create(
            &self,
            spec: &CreateSpec,
            _labd_instance_id: &str,
        ) -> Result<String, TartRpcError> {
            Ok(spec.backend_name.clone())
        }

        async fn clone_machine(
            &self,
            spec: &CloneSpec,
            _labd_instance_id: &str,
        ) -> Result<String, TartRpcError> {
            Ok(spec.target_backend_name.clone())
        }

        async fn start(&self, _backend_ref: &str, max_vms: u32) -> Result<(), TartRpcError> {
            self.last_start_max.store(max_vms, Ordering::Relaxed);
            Ok(())
        }

        async fn stop(
            &self,
            _backend_ref: &str,
            _force: bool,
            _timeout_secs: u64,
        ) -> Result<(), TartRpcError> {
            Ok(())
        }

        async fn hibernate(&self, _backend_ref: &str) -> Result<(), TartRpcError> {
            Ok(())
        }

        async fn discard_saved_state(&self, _backend_ref: &str) -> Result<(), TartRpcError> {
            Ok(())
        }

        async fn reboot(&self, _backend_ref: &str) -> Result<(), TartRpcError> {
            Ok(())
        }

        async fn delete(&self, _backend_ref: &str) -> Result<(), TartRpcError> {
            Ok(())
        }

        async fn snapshots(&self, _backend_ref: &str) -> Result<Vec<Snapshot>, TartRpcError> {
            Ok(Vec::new())
        }

        async fn snapshot(
            &self,
            _backend_ref: &str,
            _name: &str,
            _description: &str,
        ) -> Result<(), TartRpcError> {
            Ok(())
        }

        async fn revert(&self, _backend_ref: &str, _name: &str) -> Result<(), TartRpcError> {
            Ok(())
        }

        async fn delete_snapshot(
            &self,
            _backend_ref: &str,
            _name: &str,
        ) -> Result<(), TartRpcError> {
            Ok(())
        }

        async fn console_info(&self, _backend_ref: &str) -> Result<ConsoleInfo, TartRpcError> {
            Ok(ConsoleInfo {
                available: self.vnc_addr.lock().unwrap().is_some(),
                password: Some("vncpass".into()),
            })
        }

        async fn vnc_endpoint(&self, _backend_ref: &str) -> Result<SocketAddr, TartRpcError> {
            self.vnc_addr
                .lock()
                .unwrap()
                .ok_or_else(|| TartRpcError::conflict("no vnc", None))
        }

        async fn ip_address(&self, _backend_ref: &str) -> Result<Option<String>, TartRpcError> {
            Ok(self.guest_ip.lock().unwrap().clone())
        }

        async fn guest_ping(&self, _backend_ref: &str) -> Result<bool, TartRpcError> {
            Ok(true)
        }

        async fn exec(
            &self,
            _backend_ref: &str,
            program: &str,
            _args: &[String],
            _timeout_secs: u64,
        ) -> Result<ExecOutput, TartRpcError> {
            Ok(ExecOutput {
                exit_code: 0,
                stdout: format!("ran {program}"),
                stderr: String::new(),
            })
        }

        async fn push_staged_file(
            &self,
            backend_ref: &str,
            staged_host_path: &Path,
            _guest_path: &str,
        ) -> Result<u64, TartRpcError> {
            assert_eq!(
                staged_host_path.parent(),
                Some(self.staging_dir(backend_ref).as_path()),
                "push_file must stage into VirtioFS dir"
            );
            let bytes = tokio::fs::read(staged_host_path).await.unwrap();
            Ok(bytes.len() as u64)
        }

        async fn pull_to_staged_file(
            &self,
            backend_ref: &str,
            _guest_path: &str,
            staged_host_path: &Path,
        ) -> Result<u64, TartRpcError> {
            assert_eq!(
                staged_host_path.parent(),
                Some(self.staging_dir(backend_ref).as_path()),
                "pull_file must stage into VirtioFS dir"
            );
            tokio::fs::write(staged_host_path, b"pulled-data")
                .await
                .unwrap();
            Ok(11)
        }

        fn staging_dir(&self, backend_ref: &str) -> PathBuf {
            self.stage_root.join(backend_ref)
        }

        async fn screenshot(&self, _backend_ref: &str) -> Result<Vec<u8>, TartRpcError> {
            Ok(vec![0x89, b'P', b'N', b'G'])
        }

        async fn resize(
            &self,
            _backend_ref: &str,
            _resources: &Resources,
        ) -> Result<(), TartRpcError> {
            Ok(())
        }

        async fn pre_pull(&self, oci_image: &str) -> Result<(), TartRpcError> {
            self.pulled.lock().unwrap().push(oci_image.to_owned());
            Ok(())
        }
    }

    struct FakeHostMetrics;

    #[async_trait]
    impl HostMetrics for FakeHostMetrics {
        async fn sample(
            &self,
            max_vms: u32,
            running_vms: u32,
            cached_images: Vec<String>,
        ) -> NodeCapacity {
            NodeCapacity {
                hostname: "mbp-m4.local".into(),
                memory_total_mib: 49_152,
                memory_available_mib: 32_768,
                memory_reserved_mib: 8_192,
                disk_total_gib: 1000,
                disk_free_gib: 420,
                cpu_threads: 14,
                max_vms,
                running_vms,
                cached_images,
            }
        }
    }

    #[tokio::test]
    async fn local_provider_enforces_welcome_gate_and_delegates_ops() {
        let tmp = tempfile::tempdir().unwrap();
        let runner = Arc::new(FakeTartRunner::new(tmp.path().join("xfer"), "inst-mac"));
        let provider = Arc::new(LocalTartProvider::new(runner.clone(), 1));
        let metrics = Arc::new(MacNodeMetricsProbe::new(
            runner.clone(),
            Arc::new(FakeHostMetrics),
            1,
            true,
        ));
        let hooks = TartWelcomeHooks::new(provider.clone(), Some(metrics.clone()));

        // Refuses RPCs before Welcome binds instance_id.
        assert_eq!(provider.kind(), ProviderKind::Tart);
        assert_eq!(provider.list().await.unwrap_err().code(), "conflict");

        // Bind via Welcome hook.
        hooks
            .on_welcome(&WelcomeInfo {
                labd_instance_id: "inst-mac".into(),
                effective_max_vms: Some(2),
                memory_reserve_mib: 16_384,
                artifact_chunk_bytes: 64 * 1024 * 1024,
                artifact_storage_origin: None,
            })
            .await
            .unwrap();

        let vms = provider.list().await.unwrap();
        assert_eq!(vms.len(), 1);
        assert_eq!(vms[0].backend_ref, "tl-mac-1");

        provider.start("tl-mac-1").await.unwrap();
        assert_eq!(runner.last_start_max.load(Ordering::Relaxed), 2);

        // Push & pull stage cleanly through the VM's VirtioFS staging dir.
        let src = tmp.path().join("payload.bin");
        tokio::fs::write(&src, b"hello-mac").await.unwrap();
        assert_eq!(
            provider
                .push_file("tl-mac-1", &src, "/tmp/p")
                .await
                .unwrap(),
            9
        );
        let dst = tmp.path().join("out.bin");
        assert_eq!(
            provider
                .pull_file("tl-mac-1", "/tmp/p", &dst)
                .await
                .unwrap(),
            11
        );
        assert_eq!(tokio::fs::read(&dst).await.unwrap(), b"pulled-data");

        // Metrics probe merges server memory reserve floor and clamps max_vms.
        let cap = metrics.sample_capacity(Some(99)).await;
        assert_eq!(cap.max_vms, MAX_MACOS_CONCURRENT_VMS);
        assert_eq!(cap.memory_reserved_mib, 16_384);
        assert_eq!(cap.running_vms, 1);
        assert_eq!(
            cap.cached_images,
            vec!["ghcr.io/cirruslabs/macos-sequoia-base:latest"]
        );
        let caps = metrics.probe_capabilities().await;
        assert!(caps.hibernate);
        assert!(!caps.live_snapshots);
        assert!(!caps.net_slow_tc);
    }

    #[tokio::test]
    async fn console_dialer_verifies_ownership_and_blocks_ssrf() {
        let tmp = tempfile::tempdir().unwrap();
        let runner = Arc::new(FakeTartRunner::new(tmp.path().join("xfer"), "inst-owner"));
        let provider =
            Arc::new(LocalTartProvider::with_instance_id(runner.clone(), 1, "inst-owner").unwrap());
        let dialer = TartConsoleDialer::new(provider.clone());

        // Foreign/unknown VM is refused before touching sockets.
        let err = dialer
            .dial_console("tl-foreign", ConsoleProtocol::Vnc)
            .await
            .unwrap_err();
        assert!(err.message.contains("not accessible"), "{}", err.message);

        // Non-loopback VNC target is refused.
        *runner.vnc_addr.lock().unwrap() = Some("10.0.0.5:5900".parse().unwrap());
        let err = dialer
            .dial_console("tl-mac-1", ConsoleProtocol::Vnc)
            .await
            .unwrap_err();
        assert!(err.message.contains("non-loopback"), "{}", err.message);

        // Disallowed SSH metadata IP is refused.
        *runner.guest_ip.lock().unwrap() = Some("169.254.169.254".into());
        let err = dialer
            .dial_console("tl-mac-1", ConsoleProtocol::Ssh)
            .await
            .unwrap_err();
        assert!(err.message.contains("disallowed"), "{}", err.message);

        // Unsupported protocol refused.
        let err = dialer
            .dial_console("tl-mac-1", ConsoleProtocol::Rdp)
            .await
            .unwrap_err();
        assert_eq!(err.code, lab_node::RpcErrorCode::Unsupported);

        // Authoritative loopback VNC listener connects cleanly.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        *runner.vnc_addr.lock().unwrap() = Some(addr);
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            s.write_all(b"RFB 003.008\n").await.unwrap();
        });
        let mut client = dialer
            .dial_console("tl-mac-1", ConsoleProtocol::Vnc)
            .await
            .unwrap();
        let mut buf = [0u8; 12];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"RFB 003.008\n");
        server.await.unwrap();
    }
}
