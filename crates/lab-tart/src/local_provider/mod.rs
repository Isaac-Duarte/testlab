//! Local Apple Silicon macOS Tart [`Provider`] + [`lab_node_proto`] adapters.
//!
//! Reuses the concrete [`RealTartRunner`] CLI orchestration and [`crate::node::MacOsMetrics`] host
//! prober in [`crate::node`] without duplicating subprocess logic:
//! - [`LocalTartProvider`]: implements [`lab_core::Provider`] directly over
//!   `Arc<RealTartRunner>` with canonical ADR-0003 `labd_instance_id` gating.
//! - [`MacNodeMetricsProbe`]: implements [`lab_node_proto::NodeMetricsProbe`] using
//!   [`crate::node::metrics::HostMetrics`] / [`crate::node::MacOsMetrics`] (`rustix::fs::statvfs`).
//! - [`TartConsoleDialer`]: implements [`lab_node_proto::ConsoleDialer`], verifying instance
//!   ownership before dialing the VM's authoritative loopback VNC port or live guest SSH IP.
//! - [`TartWelcomeHooks`]: implements [`lab_node_proto::NodeHooks`] to bind `labd_instance_id`
//!   and `effective_max_vms` from `Welcome` and handle `EnsureImage` (`ImageRef::Oci`) pre-pulls.

mod act;
mod adapters;
mod rfb_session;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    CloneSpec, ConsoleEndpoint, ConsoleProtocol, ConsoleScope, CreateSpec, CuaProvider,
    DiscoveredMachine, DisplayGeometry, DomainSample, ExecOutput, GuestActRequest,
    GuestActResponse, GuestProvider, KeyChordStep, LabError, LabResult, MachineOpsProvider,
    MachineState, MouseStep, Ownership, ProgressFn, Provider, ProviderKind, Resources, Snapshot,
    SnapshotProvider,
};
use uuid::Uuid;

use self::rfb_session::RfbSlot;
use crate::node::host_metrics::{MacPerfSampler, TartCpuAccumulator, tart_vm_disk_used_bytes};
use crate::node::runner::{
    Access, RealTartRunner, create_private_file, ensure_private_dir, open_regular_nofollow_sync,
};
use crate::{MAX_MACOS_CONCURRENT_VMS, RpcError};

pub use adapters::{MacNodeMetricsProbe, TartConsoleDialer, TartWelcomeHooks};

const DEFAULT_STOP_TIMEOUT_SECS: u64 = 60;
const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 600;

/// Local [`Provider`] implementation backed directly by [`RealTartRunner`].
///
/// Enforces ADR-0003 startup gating: mutating and discovery operations require a non-empty
/// `labd_instance_id` bound via [`Self::bind_instance`] (or [`Self::with_instance_id`]).
pub struct LocalTartProvider {
    runner: Arc<RealTartRunner>,
    instance_id: RwLock<Option<String>>,
    effective_max_vms: AtomicU32,
    rfb_sessions: Mutex<HashMap<String, RfbSlot>>,
    perf_sampler: MacPerfSampler,
    cpu_accum: TartCpuAccumulator,
}

impl LocalTartProvider {
    /// Construct an initially unbound [`LocalTartProvider`] waiting for `Welcome.labd_instance_id`.
    pub fn new(runner: Arc<RealTartRunner>, max_vms: u32) -> Self {
        let perf_sampler = runner
            .resolved_tart_home()
            .map_or_else(MacPerfSampler::default, MacPerfSampler::new);
        Self {
            runner,
            instance_id: RwLock::new(None),
            effective_max_vms: AtomicU32::new(max_vms.clamp(1, MAX_MACOS_CONCURRENT_VMS)),
            rfb_sessions: Mutex::new(HashMap::new()),
            perf_sampler,
            cpu_accum: TartCpuAccumulator::new(),
        }
    }

    /// Construct a [`LocalTartProvider`] already bound to `labd_instance_id`.
    pub fn with_instance_id(
        runner: Arc<RealTartRunner>,
        max_vms: u32,
        labd_instance_id: impl Into<String>,
    ) -> LabResult<Self> {
        let p = Self::new(runner, max_vms);
        p.bind_instance(&labd_instance_id.into())?;
        Ok(p)
    }

    /// Underlying [`RealTartRunner`].
    pub fn runner(&self) -> &Arc<RealTartRunner> {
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

    /// Enforce ADR-0003 instance-ownership access rules (`Read`, `Use`, `Destroy`) for
    /// `backend_ref` via [`RealTartRunner::ensure_access`].
    pub async fn ensure_access(&self, backend_ref: &str, access: Access) -> LabResult<()> {
        let instance_id = self.require_instance_id()?;
        self.runner
            .ensure_access(backend_ref, &instance_id, access)
            .await
            .map_err(RpcError::into_lab_error)
    }

    /// Verify that `backend_ref` is owned by this `labd_instance_id` (`Access::Use`) before
    /// interactive console dialing or display/input access.
    pub async fn verify_instance_ownership(&self, backend_ref: &str) -> LabResult<()> {
        self.ensure_access(backend_ref, Access::Use).await
    }
}

#[async_trait]
impl Provider for LocalTartProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Tart
    }

    async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
        let id = self.require_instance_id()?;
        self.runner
            .list(&id)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn state(&self, backend_ref: &str) -> LabResult<MachineState> {
        self.ensure_access(backend_ref, Access::Read).await?;
        self.runner
            .state(backend_ref)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
        let id = self.require_instance_id()?;
        self.runner
            .create(spec, &id)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn start(&self, backend_ref: &str) -> LabResult<()> {
        self.ensure_access(backend_ref, Access::Use).await?;
        self.invalidate_rfb_session(backend_ref).await;
        self.runner
            .start(backend_ref, self.effective_max_vms())
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()> {
        self.ensure_access(backend_ref, Access::Use).await?;
        self.invalidate_rfb_session(backend_ref).await;
        self.runner
            .stop(backend_ref, force, DEFAULT_STOP_TIMEOUT_SECS)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn reboot(&self, backend_ref: &str) -> LabResult<()> {
        self.ensure_access(backend_ref, Access::Use).await?;
        self.invalidate_rfb_session(backend_ref).await;
        self.runner
            .reboot(backend_ref, self.effective_max_vms())
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn delete(&self, backend_ref: &str) -> LabResult<()> {
        self.ensure_access(backend_ref, Access::Destroy).await?;
        self.invalidate_rfb_session(backend_ref).await;
        self.runner
            .delete(backend_ref)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>> {
        self.ensure_access(backend_ref, Access::Use).await?;
        let mut out = Vec::new();
        if let Some((addr, password)) = self
            .runner
            .active_vnc(backend_ref)
            .map_err(RpcError::into_lab_error)?
            && addr.ip().is_loopback()
        {
            out.push(ConsoleEndpoint {
                protocol: ConsoleProtocol::Vnc,
                scope: ConsoleScope::HostLoopback,
                host: addr.ip().to_string(),
                port: addr.port(),
                password: Some(password),
                username: None,
            });
        }
        if let Ok(Some(raw_ip)) = self.runner.ip_address(backend_ref).await
            && let Ok(ip) = raw_ip.trim().parse::<IpAddr>()
            && !lab_node_proto::is_disallowed_guest_ip(ip)
        {
            out.push(ConsoleEndpoint {
                protocol: ConsoleProtocol::Ssh,
                scope: ConsoleScope::GuestNetwork,
                host: ip.to_string(),
                port: 22,
                password: None,
                username: None,
            });
        }
        Ok(out)
    }

    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>> {
        self.ensure_access(backend_ref, Access::Read).await?;
        self.runner
            .ip_address(backend_ref)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn domain_stats(&self) -> LabResult<HashMap<String, DomainSample>> {
        let id = self.require_instance_id()?;
        let machines = self
            .runner
            .list(&id)
            .await
            .map_err(RpcError::into_lab_error)?;
        let running: Vec<DiscoveredMachine> = machines
            .into_iter()
            .filter(|m| m.ownership == Ownership::Ours && m.state == MachineState::Running)
            .collect();

        let running_names: HashSet<&str> = running.iter().map(|m| m.backend_ref.as_str()).collect();
        self.cpu_accum.retain_running(&running_names);
        if running.is_empty() {
            return Ok(HashMap::new());
        }

        let ps_stats = self.perf_sampler.sample_vm_ps_stats().await;
        let tart_home = self
            .runner
            .resolved_tart_home()
            .unwrap_or_else(|| self.perf_sampler.tart_home().to_path_buf());
        let vm_names: Vec<String> = running.iter().map(|m| m.backend_ref.clone()).collect();
        let disk_map: HashMap<String, Option<u64>> = tokio::task::spawn_blocking(move || {
            vm_names
                .into_iter()
                .map(|name| {
                    let bytes = tart_vm_disk_used_bytes(&tart_home, &name);
                    (name, bytes)
                })
                .collect()
        })
        .await
        .unwrap_or_default();

        let mut out = HashMap::with_capacity(running.len());
        for m in running {
            let (pcpu, rss_mib) = match ps_stats.get(&m.backend_ref) {
                Some(&(cpu, rss)) => (cpu, Some(rss)),
                None => (0.0, None),
            };
            let cpu_time_ns = self.cpu_accum.record(&m.backend_ref, pcpu);
            let disk_used_bytes = disk_map
                .get(&m.backend_ref)
                .copied()
                .flatten()
                .or(m.disk_used_bytes);
            out.insert(
                m.backend_ref,
                DomainSample {
                    cpu_time_ns,
                    vcpus: m.resources.vcpus,
                    memory_used_mib: rss_mib,
                    memory_total_mib: m.resources.memory_mib,
                    disk_used_bytes,
                },
            );
        }
        Ok(out)
    }

    fn as_snapshots(&self) -> Option<&dyn SnapshotProvider> {
        Some(self)
    }

    fn as_machine_ops(&self) -> Option<&dyn MachineOpsProvider> {
        Some(self)
    }

    fn as_guest(&self) -> Option<&dyn GuestProvider> {
        Some(self)
    }

    fn as_cua(&self) -> Option<&dyn CuaProvider> {
        Some(self)
    }
}

#[async_trait]
impl SnapshotProvider for LocalTartProvider {
    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>> {
        self.ensure_access(backend_ref, Access::Read).await?;
        self.runner
            .snapshots(backend_ref)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()> {
        self.ensure_access(backend_ref, Access::Use).await?;
        self.runner
            .snapshot(backend_ref, name, description)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        self.ensure_access(backend_ref, Access::Use).await?;
        self.invalidate_rfb_session(backend_ref).await;
        self.runner
            .revert(backend_ref, name)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        self.ensure_access(backend_ref, Access::Use).await?;
        self.runner
            .delete_snapshot(backend_ref, name)
            .await
            .map_err(RpcError::into_lab_error)
    }
}

#[async_trait]
impl MachineOpsProvider for LocalTartProvider {
    async fn hibernate(&self, backend_ref: &str) -> LabResult<()> {
        self.ensure_access(backend_ref, Access::Use).await?;
        self.invalidate_rfb_session(backend_ref).await;
        self.runner
            .hibernate(backend_ref)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()> {
        self.ensure_access(backend_ref, Access::Use).await?;
        self.runner
            .resize(backend_ref, resources)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn clone_machine(&self, spec: &CloneSpec, progress: ProgressFn<'_>) -> LabResult<String> {
        let id = self.require_instance_id()?;
        let created = self
            .runner
            .clone_machine(spec, &id)
            .await
            .map_err(RpcError::into_lab_error)?;
        progress(1.0);
        Ok(created)
    }
}

#[async_trait]
impl GuestProvider for LocalTartProvider {
    async fn guest_ping(&self, backend_ref: &str) -> LabResult<bool> {
        self.ensure_access(backend_ref, Access::Read).await?;
        self.runner
            .guest_ping(backend_ref)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        timeout: Option<Duration>,
    ) -> LabResult<ExecOutput> {
        self.ensure_access(backend_ref, Access::Use).await?;
        let secs = timeout.map_or(DEFAULT_EXEC_TIMEOUT_SECS, |d| d.as_secs().max(1));
        self.runner
            .exec(backend_ref, program, args, secs)
            .await
            .map_err(RpcError::into_lab_error)
    }

    async fn push_file(&self, backend_ref: &str, local: &Path, guest_path: &str) -> LabResult<u64> {
        self.ensure_access(backend_ref, Access::Use).await?;
        let stage_dir = self
            .runner
            .checked_staging_dir(backend_ref)
            .map_err(RpcError::into_lab_error)?;

        // If `local` is already inside the VM's VirtioFS staging dir, push directly.
        if local.parent() == Some(stage_dir.as_path()) {
            return self
                .runner
                .push_staged_file(backend_ref, local, guest_path)
                .await
                .map_err(RpcError::into_lab_error);
        }

        // Otherwise stage a private 0600 copy inside the VM's VirtioFS share directory so the
        // VirtioFS fast-path works seamlessly for large payloads.
        ensure_private_dir(&stage_dir)
            .await
            .map_err(RpcError::into_lab_error)?;
        let staged = stage_dir.join(format!("push-{}.tmp", Uuid::new_v4().simple()));
        let mut dst = create_private_file(&staged)
            .await
            .map_err(RpcError::into_lab_error)?;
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
            .map_err(RpcError::into_lab_error);
        let _ = tokio::fs::remove_file(&staged).await;
        res
    }

    async fn pull_file(&self, backend_ref: &str, guest_path: &str, local: &Path) -> LabResult<u64> {
        self.ensure_access(backend_ref, Access::Use).await?;
        let stage_dir = self
            .runner
            .checked_staging_dir(backend_ref)
            .map_err(RpcError::into_lab_error)?;

        if local.parent() == Some(stage_dir.as_path()) {
            return self
                .runner
                .pull_to_staged_file(backend_ref, guest_path, local)
                .await
                .map_err(RpcError::into_lab_error);
        }

        ensure_private_dir(&stage_dir)
            .await
            .map_err(RpcError::into_lab_error)?;
        let staged = stage_dir.join(format!("pull-{}.tmp", Uuid::new_v4().simple()));
        let _bytes = match self
            .runner
            .pull_to_staged_file(backend_ref, guest_path, &staged)
            .await
        {
            Ok(n) => n,
            Err(e) => {
                let _ = tokio::fs::remove_file(&staged).await;
                return Err(e.into_lab_error());
            }
        };

        let staged_read = staged.clone();
        let dest_path = local.to_path_buf();
        let copy_res = tokio::task::spawn_blocking(move || -> Result<u64, RpcError> {
            // Open staged file with O_NOFOLLOW + fstat regular-file verification instead of
            // renaming/copying by path, defeating guest-to-host VirtioFS symlink attacks.
            let (mut src_file, _meta) = open_regular_nofollow_sync(&staged_read)?;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            let mut dst_file = opts.open(&dest_path).map_err(|e| {
                RpcError::backend(
                    format!(
                        "couldn't write pulled Tart file to {}: {e}",
                        dest_path.display()
                    ),
                    None,
                )
            })?;
            std::io::copy(&mut src_file, &mut dst_file).map_err(|e| {
                RpcError::backend(
                    format!(
                        "couldn't copy pulled Tart file to {}: {e}",
                        dest_path.display()
                    ),
                    None,
                )
            })
        })
        .await
        .map_err(|e| LabError::backend(format!("pull copy task panicked: {e}"), None))?;
        let _ = tokio::fs::remove_file(&staged).await;
        copy_res.map_err(RpcError::into_lab_error)
    }
}

#[async_trait]
impl CuaProvider for LocalTartProvider {
    async fn screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>> {
        self.rfb_screenshot(backend_ref).await
    }

    async fn send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()> {
        self.rfb_send_key(backend_ref, keycodes).await
    }

    async fn send_key_sequence(
        &self,
        backend_ref: &str,
        steps: &[KeyChordStep],
        default_delay_ms: u32,
    ) -> LabResult<()> {
        self.rfb_send_key_sequence(backend_ref, steps, default_delay_ms)
            .await
    }

    async fn send_mouse_sequence(&self, backend_ref: &str, steps: &[MouseStep]) -> LabResult<()> {
        self.rfb_send_mouse_sequence(backend_ref, steps).await
    }

    async fn display_geometry(&self, backend_ref: &str) -> LabResult<DisplayGeometry> {
        self.rfb_display_geometry(backend_ref).await
    }

    async fn release_all_inputs(&self, backend_ref: &str) -> LabResult<()> {
        self.rfb_release_all_inputs(backend_ref).await
    }

    async fn execute_guest_act(
        &self,
        backend_ref: &str,
        req: &GuestActRequest,
    ) -> LabResult<GuestActResponse> {
        self.execute_guest_act_impl(backend_ref, req).await
    }
}
