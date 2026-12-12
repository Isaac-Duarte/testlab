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

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use lab_core::{
    CloneSpec, ConsoleEndpoint, ConsoleProtocol, ConsoleScope, CreateSpec, DiscoveredMachine,
    DisplayGeometry, ExecOutput, GuestActRequest, GuestActResponse, GuestActStep, KeyChordStep,
    LabError, LabResult, MachineState, MouseInputEvent, MouseStep, NodeCapabilities, NodeCapacity,
    ProgressFn, Provider, ProviderKind, Resources, ScreenshotFormat, ScreenshotMeta, SettleOptions,
    SettleReport, Snapshot, execute_guest_act_default,
};
use lab_node::client::{ConsoleDialer, NodeHooks, NodeMetricsProbe, RpcContext, WelcomeInfo};
use lab_node::protocol::{ImageRef, RpcError as NodeRpcError};
use lab_rfb::{
    DEFAULT_RFB_IO_TIMEOUT, RfbClient, RfbError, RfbMouseAction, RgbFrame, chord_to_keysyms,
    wait_for_visual_settle, wait_for_visual_settle_from,
};
use tokio::net::TcpStream;
use uuid::Uuid;

use crate::node::metrics::HostMetrics;
use crate::node::runner::{
    TartRunner, create_private_file, ensure_private_dir, validate_safe_ident,
};
use crate::{MAX_MACOS_CONCURRENT_VMS, RpcError as TartRpcError, lock_unpoison};

const DEFAULT_STOP_TIMEOUT_SECS: u64 = 60;
const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 600;
const CONSOLE_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(not(test))]
const DEFAULT_KEY_HOLD: Duration = Duration::from_millis(25);
#[cfg(test)]
const DEFAULT_KEY_HOLD: Duration = Duration::ZERO;

struct CachedRfbSession {
    endpoint: SocketAddr,
    client: RfbClient,
}

type RfbSlot = Arc<tokio::sync::Mutex<Option<CachedRfbSession>>>;

enum RfbCommand<'a> {
    Geometry,
    CaptureRgb,
    CapturePng,
    KeyChord {
        keycodes: &'a [u32],
        hold: Duration,
    },
    KeyChordSteps {
        steps: &'a [KeyChordStep],
        default_hold: Duration,
        default_delay: Duration,
    },
    MouseEvents(&'a [MouseInputEvent]),
    MouseSteps(&'a [MouseStep]),
    MouseAction(&'a RfbMouseAction),
    WaitSettle {
        baseline: Option<&'a RgbFrame>,
        opts: &'a SettleOptions,
    },
}

enum RfbCommandOutput {
    Geometry((u32, u32)),
    Rgb(RgbFrame),
    Png(Vec<u8>),
    Settled(RgbFrame, SettleReport),
    Unit,
}

impl RfbCommand<'_> {
    async fn execute(&self, client: &mut RfbClient) -> Result<RfbCommandOutput, RfbError> {
        match *self {
            Self::Geometry => Ok(RfbCommandOutput::Geometry(client.framebuffer_dimensions())),
            Self::CaptureRgb => client.capture_rgb_frame().await.map(RfbCommandOutput::Rgb),
            Self::CapturePng => client.capture_png().await.map(RfbCommandOutput::Png),
            Self::KeyChord { keycodes, hold } => client
                .send_key_chord(keycodes, hold)
                .await
                .map(|()| RfbCommandOutput::Unit),
            Self::KeyChordSteps {
                steps,
                default_hold,
                default_delay,
            } => client
                .send_key_chord_steps(steps, default_hold, default_delay)
                .await
                .map(|()| RfbCommandOutput::Unit),
            Self::MouseEvents(events) => client
                .send_mouse_events(events)
                .await
                .map(|()| RfbCommandOutput::Unit),
            Self::MouseSteps(steps) => client
                .send_mouse_steps(steps)
                .await
                .map(|()| RfbCommandOutput::Unit),
            Self::MouseAction(action) => client
                .send_mouse_action(action)
                .await
                .map(|()| RfbCommandOutput::Unit),
            Self::WaitSettle { baseline, opts } => {
                let (frame, report) = if let Some(base) = baseline {
                    wait_for_visual_settle_from(client, Some(base), opts).await?
                } else {
                    wait_for_visual_settle(client, opts).await?
                };
                Ok(RfbCommandOutput::Settled(frame, report))
            }
        }
    }
}

const fn step_needs_geometry(step: &GuestActStep) -> bool {
    matches!(
        step,
        GuestActStep::Click { .. }
            | GuestActStep::DoubleClick { .. }
            | GuestActStep::TripleClick { .. }
            | GuestActStep::RightClick { .. }
            | GuestActStep::MiddleClick { .. }
            | GuestActStep::Move { .. }
            | GuestActStep::MouseDown { .. }
            | GuestActStep::MouseUp { .. }
            | GuestActStep::Drag { .. }
            | GuestActStep::Scroll { .. }
    )
}

fn tart_err_to_lab(err: TartRpcError) -> LabError {
    err.into_lab_error()
}

const fn tart_err_to_node(err: TartRpcError) -> NodeRpcError {
    err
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
    rfb_sessions: Mutex<HashMap<String, RfbSlot>>,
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
            rfb_sessions: Mutex::new(HashMap::new()),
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

    fn rfb_slot(&self, backend_ref: &str) -> RfbSlot {
        let mut map = lock_unpoison(&self.rfb_sessions);
        map.entry(backend_ref.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone()
    }

    async fn invalidate_rfb_session(&self, backend_ref: &str) {
        let slot = lock_unpoison(&self.rfb_sessions).remove(backend_ref);
        if let Some(slot) = slot {
            let mut guard = slot.lock().await;
            *guard = None;
        }
    }

    async fn resolve_loopback_vnc_after_ownership(
        &self,
        backend_ref: &str,
    ) -> LabResult<(SocketAddr, Option<String>)> {
        let addr = self
            .runner
            .vnc_endpoint(backend_ref)
            .await
            .map_err(tart_err_to_lab)?;
        if !addr.ip().is_loopback() {
            return Err(LabError::invalid(
                format!(
                    "Refusing to dial non-loopback Tart VNC address {} for '{backend_ref}'",
                    addr.ip()
                ),
                None,
            ));
        }
        let info = self
            .runner
            .console_info(backend_ref)
            .await
            .map_err(tart_err_to_lab)?;
        Ok((addr, info.password))
    }

    async fn run_rfb(&self, backend_ref: &str, cmd: RfbCommand<'_>) -> LabResult<RfbCommandOutput> {
        self.verify_instance_ownership(backend_ref).await?;
        let (addr, password) = self
            .resolve_loopback_vnc_after_ownership(backend_ref)
            .await?;
        self.run_rfb_at(backend_ref, addr, password.as_deref(), &cmd)
            .await
    }

    async fn run_rfb_at(
        &self,
        backend_ref: &str,
        addr: SocketAddr,
        password: Option<&str>,
        cmd: &RfbCommand<'_>,
    ) -> LabResult<RfbCommandOutput> {
        let slot = self.rfb_slot(backend_ref);
        let mut guard = slot.lock().await;

        let mut reused = false;
        let needs_connect = match guard.as_ref() {
            Some(sess) if sess.endpoint == addr => {
                reused = true;
                false
            }
            _ => true,
        };
        if needs_connect {
            *guard = None;
            let client = RfbClient::connect_loopback(addr, password, DEFAULT_RFB_IO_TIMEOUT)
                .await
                .map_err(RfbError::into_lab_error)?;
            *guard = Some(CachedRfbSession {
                endpoint: addr,
                client,
            });
        }

        let Some(sess) = guard.as_mut() else {
            return Err(LabError::backend("RFB session unexpectedly missing", None));
        };
        match cmd.execute(&mut sess.client).await {
            Ok(val) => Ok(val),
            Err(err) if reused && err.is_transport_error() => {
                tracing::debug!(
                    vm = %backend_ref,
                    error = %err,
                    "stale loopback RFB session failed; reconnecting once"
                );
                *guard = None;
                let mut client =
                    RfbClient::connect_loopback(addr, password, DEFAULT_RFB_IO_TIMEOUT)
                        .await
                        .map_err(RfbError::into_lab_error)?;
                match cmd.execute(&mut client).await {
                    Ok(val) => {
                        *guard = Some(CachedRfbSession {
                            endpoint: addr,
                            client,
                        });
                        Ok(val)
                    }
                    Err(retry_err) => Err(retry_err.into_lab_error()),
                }
            }
            Err(err) => {
                if err.is_transport_error() {
                    *guard = None;
                }
                Err(err.into_lab_error())
            }
        }
    }

    /// Capture the running VM's raw 8-bit RGB framebuffer over loopback RFB (for visual-settle
    /// diffing and lossless encoding).
    pub async fn capture_rgb_frame(&self, backend_ref: &str) -> LabResult<RgbFrame> {
        match self.run_rfb(backend_ref, RfbCommand::CaptureRgb).await? {
            RfbCommandOutput::Rgb(frame) => Ok(frame),
            _ => Err(LabError::backend("unexpected RFB frame result", None)),
        }
    }

    /// Execute a high-level pixel-space [`RfbMouseAction`] (`Click`, `DoubleClick`, `Drag`,
    /// `Scroll`, etc.) over loopback RFB.
    pub async fn send_mouse_action(
        &self,
        backend_ref: &str,
        action: &RfbMouseAction,
    ) -> LabResult<()> {
        let _ = self
            .run_rfb(backend_ref, RfbCommand::MouseAction(action))
            .await?;
        Ok(())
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
        self.invalidate_rfb_session(backend_ref).await;
        self.runner
            .stop(backend_ref, force, self.stop_timeout_secs)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn hibernate(&self, backend_ref: &str) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.invalidate_rfb_session(backend_ref).await;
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
        self.invalidate_rfb_session(backend_ref).await;
        self.runner
            .reboot(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn delete(&self, backend_ref: &str) -> LabResult<()> {
        let _ = self.require_instance_id()?;
        self.invalidate_rfb_session(backend_ref).await;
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
        self.invalidate_rfb_session(backend_ref).await;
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
        self.verify_instance_ownership(backend_ref).await?;

        // Primary zero-TCC path: capture directly from the VM's authoritative loopback RFB server.
        match self.resolve_loopback_vnc_after_ownership(backend_ref).await {
            Ok((addr, password)) => {
                match self
                    .run_rfb_at(
                        backend_ref,
                        addr,
                        password.as_deref(),
                        &RfbCommand::CapturePng,
                    )
                    .await
                {
                    Ok(RfbCommandOutput::Png(png)) => return Ok(png),
                    Ok(_) => {}
                    Err(rfb_err) => {
                        tracing::debug!(
                            vm = %backend_ref,
                            error = %rfb_err,
                            "loopback RFB screenshot failed; falling back to guest screencapture"
                        );
                    }
                }
            }
            Err(vnc_err) => {
                // Never silently fall back on an explicit SSRF / non-loopback rejection.
                if matches!(vnc_err, LabError::Invalid { .. }) {
                    return Err(vnc_err);
                }
                tracing::debug!(
                    vm = %backend_ref,
                    error = %vnc_err,
                    "loopback VNC unavailable for screenshot; falling back to guest screencapture"
                );
            }
        }

        self.runner
            .screenshot(backend_ref)
            .await
            .map_err(tart_err_to_lab)
    }

    async fn send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()> {
        if keycodes.is_empty() {
            self.verify_instance_ownership(backend_ref).await?;
            return Ok(());
        }
        chord_to_keysyms(keycodes).map_err(RfbError::into_lab_error)?;
        let _ = self
            .run_rfb(
                backend_ref,
                RfbCommand::KeyChord {
                    keycodes,
                    hold: DEFAULT_KEY_HOLD,
                },
            )
            .await?;
        Ok(())
    }

    async fn send_mouse(&self, backend_ref: &str, events: &[MouseInputEvent]) -> LabResult<()> {
        if events.is_empty() {
            self.verify_instance_ownership(backend_ref).await?;
            return Ok(());
        }
        let _ = self
            .run_rfb(backend_ref, RfbCommand::MouseEvents(events))
            .await?;
        Ok(())
    }

    async fn send_key_sequence(
        &self,
        backend_ref: &str,
        steps: &[KeyChordStep],
        default_delay_ms: u32,
    ) -> LabResult<()> {
        if steps.is_empty() {
            self.verify_instance_ownership(backend_ref).await?;
            return Ok(());
        }
        for step in steps {
            if !step.keycodes.is_empty() {
                chord_to_keysyms(&step.keycodes).map_err(RfbError::into_lab_error)?;
            }
        }
        let _ = self
            .run_rfb(
                backend_ref,
                RfbCommand::KeyChordSteps {
                    steps,
                    default_hold: DEFAULT_KEY_HOLD,
                    default_delay: Duration::from_millis(u64::from(default_delay_ms)),
                },
            )
            .await?;
        Ok(())
    }

    async fn send_mouse_sequence(&self, backend_ref: &str, steps: &[MouseStep]) -> LabResult<()> {
        if steps.is_empty() {
            self.verify_instance_ownership(backend_ref).await?;
            return Ok(());
        }
        let _ = self
            .run_rfb(backend_ref, RfbCommand::MouseSteps(steps))
            .await?;
        Ok(())
    }

    async fn display_geometry(&self, backend_ref: &str) -> LabResult<DisplayGeometry> {
        self.verify_instance_ownership(backend_ref).await?;
        match self.resolve_loopback_vnc_after_ownership(backend_ref).await {
            Ok((addr, password)) => {
                match self
                    .run_rfb_at(
                        backend_ref,
                        addr,
                        password.as_deref(),
                        &RfbCommand::Geometry,
                    )
                    .await
                {
                    Ok(RfbCommandOutput::Geometry((w, h))) => {
                        return Ok(DisplayGeometry::from_physical(w, h));
                    }
                    Ok(_) => {}
                    Err(rfb_err) => {
                        tracing::debug!(
                            vm = %backend_ref,
                            error = %rfb_err,
                            "loopback RFB geometry failed; falling back to PNG screenshot IHDR"
                        );
                    }
                }
            }
            Err(vnc_err) => {
                if matches!(vnc_err, LabError::Invalid { .. }) {
                    return Err(vnc_err);
                }
            }
        }

        let png = self
            .runner
            .screenshot(backend_ref)
            .await
            .map_err(tart_err_to_lab)?;
        let (w, h) = lab_core::mouse::png_dimensions(&png).ok_or_else(|| {
            LabError::backend(
                "Couldn't determine display geometry from screenshot PNG header",
                None,
            )
        })?;
        Ok(DisplayGeometry::from_physical(w, h))
    }

    async fn release_all_inputs(&self, backend_ref: &str) -> LabResult<()> {
        self.verify_instance_ownership(backend_ref).await?;
        let slot = {
            let map = lock_unpoison(&self.rfb_sessions);
            map.get(backend_ref).cloned()
        };
        if let Some(slot) = slot {
            let mut guard = slot.lock().await;
            if let Some(sess) = guard.as_mut()
                && let Err(err) = sess.client.release_all_inputs().await
            {
                if err.is_transport_error() {
                    *guard = None;
                }
                return Err(err.into_lab_error());
            }
        }
        Ok(())
    }

    async fn execute_guest_act(
        &self,
        backend_ref: &str,
        req: &GuestActRequest,
    ) -> LabResult<GuestActResponse> {
        self.verify_instance_ownership(backend_ref).await?;

        let pre_frame = if req.settle.is_some() {
            match self.capture_rgb_frame(backend_ref).await {
                Ok(frame) => Some(frame),
                Err(err @ LabError::Invalid { .. }) => return Err(err),
                Err(_) => None,
            }
        } else {
            None
        };

        let mut cached_geom = match (req.screen_width, req.screen_height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some(DisplayGeometry::from_physical(w, h)),
            _ => pre_frame
                .as_ref()
                .map(|f| DisplayGeometry::from_physical(f.width, f.height)),
        };

        let mut steps_executed = 0u32;
        let mut failed_step = None;
        let mut failure_error = None;

        for (idx, step) in req.steps.iter().enumerate() {
            if let GuestActStep::Sleep { ms } = step {
                if *ms > 0 {
                    tokio::time::sleep(Duration::from_millis(u64::from(*ms))).await;
                }
                steps_executed = steps_executed.saturating_add(1);
                continue;
            }

            if step_needs_geometry(step) && cached_geom.is_none() {
                match self.display_geometry(backend_ref).await {
                    Ok(geom) => cached_geom = Some(geom),
                    Err(err) => {
                        let _ = self.release_all_inputs(backend_ref).await;
                        failed_step = Some(u32::try_from(idx).unwrap_or(u32::MAX));
                        failure_error = Some(err.to_string());
                        break;
                    }
                }
            }

            let single = GuestActRequest {
                steps: vec![step.clone()],
                settle: None,
                include_screenshot: false,
                max_long_edge: None,
                format: None,
                intent: None,
                screen_width: cached_geom.map(|g| g.width),
                screen_height: cached_geom.map(|g| g.height),
            };
            let res = execute_guest_act_default(self, backend_ref, &single).await?;
            if res.failed_step.is_some() {
                failed_step = Some(u32::try_from(idx).unwrap_or(u32::MAX));
                failure_error = res.error;
                break;
            }
            steps_executed = steps_executed.saturating_add(1);
        }

        let (settled_frame, settle_report) = if failed_step.is_none()
            && let Some(ref settle_opts) = req.settle
        {
            match self
                .run_rfb(
                    backend_ref,
                    RfbCommand::WaitSettle {
                        baseline: pre_frame.as_ref(),
                        opts: settle_opts,
                    },
                )
                .await
            {
                Ok(RfbCommandOutput::Settled(frame, report)) => (Some(frame), Some(report)),
                Ok(_) => (None, None),
                Err(err) => return Err(err),
            }
        } else {
            (None, None)
        };

        let (screenshot_base64, screenshot_meta) = if req.include_screenshot {
            let png_res = if let Some(frame) = settled_frame {
                frame.to_png().map_err(RfbError::into_lab_error)
            } else {
                self.screenshot(backend_ref).await
            };
            match png_res {
                Ok(png) => {
                    let (w, h) = lab_core::mouse::png_dimensions(&png).unwrap_or((0, 0));
                    let geom = cached_geom
                        .filter(|g| g.width == w && g.height == h)
                        .unwrap_or_else(|| DisplayGeometry::from_physical(w, h));
                    let meta = ScreenshotMeta {
                        width: w,
                        height: h,
                        full_width: w,
                        full_height: h,
                        logical_width: geom.logical_width,
                        logical_height: geom.logical_height,
                        scale_factor: geom.scale_factor,
                        crop_x: 0,
                        crop_y: 0,
                        format: ScreenshotFormat::Png,
                    };
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                    (Some(b64), Some(meta))
                }
                Err(err) if failed_step.is_none() => return Err(err),
                Err(_) => (None, None),
            }
        } else {
            (None, None)
        };

        Ok(GuestActResponse {
            steps_executed,
            failed_step,
            error: failure_error,
            settle: settle_report,
            screenshot_base64,
            screenshot_meta,
        })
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
            send_key: true,
            send_mouse: true,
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
    use crate::ConsoleInfo;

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
        assert!(caps.send_key);
        assert!(caps.send_mouse);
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

    #[tokio::test]
    async fn local_provider_rfb_screenshot_keys_mouse_and_ownership_guards() {
        use lab_core::keymap::code;
        use lab_core::mouse::{png_dimensions, scale_to_tablet};
        use lab_core::{MouseButton, MouseInputEvent};

        use lab_rfb::auth::vnc_des_encrypt_challenge;
        use lab_rfb::frame::PixelFormat;
        use lab_rfb::keysym::x11;
        use lab_rfb::{RFB_VERSION_3_8, RfbMouseAction, RfbMouseButton, button_mask};

        let tmp = tempfile::tempdir().unwrap();
        let runner = Arc::new(FakeTartRunner::new(tmp.path().join("xfer"), "inst-owner"));
        let provider =
            Arc::new(LocalTartProvider::with_instance_id(runner.clone(), 2, "inst-owner").unwrap());

        // Without active VNC, screenshot falls back to runner.screenshot().
        assert_eq!(
            provider.screenshot("tl-mac-1").await.unwrap(),
            vec![0x89, b'P', b'N', b'G']
        );

        // Foreign VM is rejected before RFB or fallback.
        assert_eq!(
            provider.screenshot("tl-foreign").await.unwrap_err().code(),
            "invalid"
        );
        assert_eq!(
            provider
                .send_key("tl-foreign", &[code::ENTER])
                .await
                .unwrap_err()
                .code(),
            "invalid"
        );

        // Non-loopback VNC endpoint is rejected by screenshot and input (zero-SSRF).
        *runner.vnc_addr.lock().unwrap() = Some("10.0.0.5:5900".parse().unwrap());
        assert_eq!(
            provider.screenshot("tl-mac-1").await.unwrap_err().code(),
            "invalid"
        );
        assert_eq!(
            provider
                .send_key("tl-mac-1", &[code::ENTER])
                .await
                .unwrap_err()
                .code(),
            "invalid"
        );

        // Start a real loopback RFB 3.8 mock server with VNC DES password "vncpass".
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        *runner.vnc_addr.lock().unwrap() = Some(addr);

        let recorded_keys = Arc::new(Mutex::new(Vec::<(bool, u32)>::new()));
        let recorded_ptrs = Arc::new(Mutex::new(Vec::<(u8, u16, u16)>::new()));
        let rk = recorded_keys.clone();
        let rp = recorded_ptrs.clone();

        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let rk = rk.clone();
                let rp = rp.clone();
                tokio::spawn(async move {
                    if s.write_all(RFB_VERSION_3_8).await.is_err() {
                        return;
                    }
                    let mut cver = [0u8; 12];
                    if s.read_exact(&mut cver).await.is_err() {
                        return;
                    }
                    if s.write_all(&[1, 2]).await.is_err() {
                        return;
                    }
                    if s.read_u8().await.ok() != Some(2) {
                        return;
                    }
                    let challenge = [0x42u8; 16];
                    if s.write_all(&challenge).await.is_err() {
                        return;
                    }
                    let mut resp = [0u8; 16];
                    if s.read_exact(&mut resp).await.is_err() {
                        return;
                    }
                    if resp != vnc_des_encrypt_challenge(b"vncpass", &challenge) {
                        let _ = s.write_all(&1u32.to_be_bytes()).await;
                        return;
                    }
                    if s.write_all(&0u32.to_be_bytes()).await.is_err() {
                        return;
                    }
                    if s.read_u8().await.is_err() {
                        return;
                    }
                    let mut init = Vec::new();
                    init.extend_from_slice(&400u16.to_be_bytes());
                    init.extend_from_slice(&200u16.to_be_bytes());
                    init.extend_from_slice(&PixelFormat::bgra32_le().to_wire());
                    init.extend_from_slice(&3u32.to_be_bytes());
                    init.extend_from_slice(b"mac");
                    if s.write_all(&init).await.is_err() {
                        return;
                    }

                    while let Ok(msg) = s.read_u8().await {
                        match msg {
                            0 => {
                                let mut b = [0u8; 19];
                                if s.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                            }
                            2 => {
                                let _ = s.read_u8().await;
                                let Ok(n) = s.read_u16().await else {
                                    break;
                                };
                                let mut b = vec![0u8; usize::from(n) * 4];
                                if s.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                            }
                            3 => {
                                let mut req = [0u8; 9];
                                if s.read_exact(&mut req).await.is_err() {
                                    break;
                                }
                                let mut out = Vec::new();
                                out.push(0);
                                out.push(0);
                                out.extend_from_slice(&1u16.to_be_bytes());
                                out.extend_from_slice(&0u16.to_be_bytes());
                                out.extend_from_slice(&0u16.to_be_bytes());
                                out.extend_from_slice(&400u16.to_be_bytes());
                                out.extend_from_slice(&200u16.to_be_bytes());
                                out.extend_from_slice(&0i32.to_be_bytes());
                                out.resize(out.len() + 400 * 200 * 4, 0x7f);
                                if s.write_all(&out).await.is_err() {
                                    break;
                                }
                            }
                            4 => {
                                let mut b = [0u8; 7];
                                if s.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                                let ks = u32::from_be_bytes([b[3], b[4], b[5], b[6]]);
                                rk.lock().unwrap().push((b[0] != 0, ks));
                            }
                            5 => {
                                let mut b = [0u8; 5];
                                if s.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                                let x = u16::from_be_bytes([b[1], b[2]]);
                                let y = u16::from_be_bytes([b[3], b[4]]);
                                rp.lock().unwrap().push((b[0], x, y));
                            }
                            _ => break,
                        }
                    }
                });
            }
        });

        // Primary RFB screenshot produces a real 400x200 PNG.
        let png = provider.screenshot("tl-mac-1").await.unwrap();
        assert_eq!(png_dimensions(&png), Some((400, 200)));
        assert_eq!(
            provider.display_geometry("tl-mac-1").await.unwrap(),
            DisplayGeometry::from_physical(400, 200)
        );

        // Keyboard injection (Cmd+V) via Provider::send_key.
        provider
            .send_key("tl-mac-1", &[code::LEFTMETA, code::V])
            .await
            .unwrap();

        // Multi-call mouse move -> button down -> button up preserves coordinates across calls.
        let tx = scale_to_tablet(100, 400).unwrap();
        let ty = scale_to_tablet(50, 200).unwrap();
        provider
            .send_mouse("tl-mac-1", &[MouseInputEvent::AbsMove { x: tx, y: ty }])
            .await
            .unwrap();
        provider
            .send_mouse(
                "tl-mac-1",
                &[MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: true,
                }],
            )
            .await
            .unwrap();
        provider
            .send_mouse(
                "tl-mac-1",
                &[MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: false,
                }],
            )
            .await
            .unwrap();

        // High-level helper action.
        provider
            .send_mouse_action(
                "tl-mac-1",
                &RfbMouseAction::Click {
                    x: 20,
                    y: 30,
                    button: RfbMouseButton::Right,
                    hold: Duration::ZERO,
                },
            )
            .await
            .unwrap();

        // Stopping invalidates cached RFB session cleanly.
        provider.stop("tl-mac-1", false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        assert_eq!(
            *recorded_keys.lock().unwrap(),
            vec![
                (true, x11::SUPER_L),
                (true, u32::from(b'v')),
                (false, u32::from(b'v')),
                (false, x11::SUPER_L),
            ]
        );
        assert_eq!(
            *recorded_ptrs.lock().unwrap(),
            vec![
                (0, 100, 50),
                (button_mask::LEFT, 100, 50),
                (0, 100, 50),
                (0, 20, 30),
                (button_mask::RIGHT, 20, 30),
                (0, 20, 30),
            ]
        );
    }

    #[tokio::test]
    async fn local_provider_cua_sequences_release_and_execute_guest_act_with_settle() {
        use std::sync::atomic::AtomicUsize;

        use lab_core::keymap::code;
        use lab_core::{CropRegion, KeyAction, MouseButton};
        use lab_rfb::auth::vnc_des_encrypt_challenge;
        use lab_rfb::frame::PixelFormat;
        use lab_rfb::keysym::x11;
        use lab_rfb::{RFB_VERSION_3_8, button_mask};

        let tmp = tempfile::tempdir().unwrap();
        let runner = Arc::new(FakeTartRunner::new(tmp.path().join("xfer"), "inst-owner"));
        let provider =
            Arc::new(LocalTartProvider::with_instance_id(runner.clone(), 2, "inst-owner").unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        *runner.vnc_addr.lock().unwrap() = Some(addr);

        let recorded_keys = Arc::new(Mutex::new(Vec::<(bool, u32)>::new()));
        let recorded_ptrs = Arc::new(Mutex::new(Vec::<(u8, u16, u16)>::new()));
        let frame_idx = Arc::new(AtomicUsize::new(0));
        let rk = recorded_keys.clone();
        let rp = recorded_ptrs.clone();
        let fi = frame_idx.clone();

        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let rk = rk.clone();
                let rp = rp.clone();
                let fi = fi.clone();
                tokio::spawn(async move {
                    if s.write_all(RFB_VERSION_3_8).await.is_err() {
                        return;
                    }
                    let mut cver = [0u8; 12];
                    if s.read_exact(&mut cver).await.is_err() {
                        return;
                    }
                    if s.write_all(&[1, 2]).await.is_err() {
                        return;
                    }
                    if s.read_u8().await.ok() != Some(2) {
                        return;
                    }
                    let challenge = [0x11u8; 16];
                    if s.write_all(&challenge).await.is_err() {
                        return;
                    }
                    let mut resp = [0u8; 16];
                    if s.read_exact(&mut resp).await.is_err() {
                        return;
                    }
                    if resp != vnc_des_encrypt_challenge(b"vncpass", &challenge) {
                        let _ = s.write_all(&1u32.to_be_bytes()).await;
                        return;
                    }
                    if s.write_all(&0u32.to_be_bytes()).await.is_err() {
                        return;
                    }
                    if s.read_u8().await.is_err() {
                        return;
                    }
                    let mut init = Vec::new();
                    init.extend_from_slice(&40u16.to_be_bytes());
                    init.extend_from_slice(&20u16.to_be_bytes());
                    init.extend_from_slice(&PixelFormat::bgra32_le().to_wire());
                    init.extend_from_slice(&3u32.to_be_bytes());
                    init.extend_from_slice(b"mac");
                    if s.write_all(&init).await.is_err() {
                        return;
                    }

                    while let Ok(msg) = s.read_u8().await {
                        match msg {
                            0 => {
                                let mut b = [0u8; 19];
                                if s.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                            }
                            2 => {
                                let _ = s.read_u8().await;
                                let Ok(n) = s.read_u16().await else {
                                    break;
                                };
                                let mut b = vec![0u8; usize::from(n) * 4];
                                if s.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                            }
                            3 => {
                                let mut req = [0u8; 9];
                                if s.read_exact(&mut req).await.is_err() {
                                    break;
                                }
                                let n = fi.fetch_add(1, Ordering::Relaxed);
                                let mut out = Vec::new();
                                out.push(0);
                                out.push(0);
                                out.extend_from_slice(&1u16.to_be_bytes());
                                out.extend_from_slice(&0u16.to_be_bytes());
                                out.extend_from_slice(&0u16.to_be_bytes());
                                out.extend_from_slice(&40u16.to_be_bytes());
                                out.extend_from_slice(&20u16.to_be_bytes());
                                out.extend_from_slice(&0i32.to_be_bytes());
                                // Frame 0 (pre-action): dark gray; subsequent frames: draw a
                                // bright 10x5 box at (5..15, 4..9) then hold steady.
                                for y in 0..20u16 {
                                    for x in 0..40u16 {
                                        let bright =
                                            n >= 1 && (5..15).contains(&x) && (4..9).contains(&y);
                                        let v = if bright { 240u8 } else { 20u8 };
                                        out.extend_from_slice(&[v, v, v, 0xff]);
                                    }
                                }
                                if s.write_all(&out).await.is_err() {
                                    break;
                                }
                            }
                            4 => {
                                let mut b = [0u8; 7];
                                if s.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                                let ks = u32::from_be_bytes([b[3], b[4], b[5], b[6]]);
                                rk.lock().unwrap().push((b[0] != 0, ks));
                            }
                            5 => {
                                let mut b = [0u8; 5];
                                if s.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                                let x = u16::from_be_bytes([b[1], b[2]]);
                                let y = u16::from_be_bytes([b[3], b[4]]);
                                rp.lock().unwrap().push((b[0], x, y));
                            }
                            _ => break,
                        }
                    }
                });
            }
        });

        // 1. Provider::send_key_sequence with split Down + release_all_inputs releases stuck keys.
        provider
            .send_key_sequence(
                "tl-mac-1",
                &[KeyChordStep {
                    keycodes: vec![code::LEFTCTRL],
                    action: KeyAction::Down,
                    delay_ms: None,
                }],
                0,
            )
            .await
            .unwrap();
        provider.release_all_inputs("tl-mac-1").await.unwrap();

        // 2. Provider::send_mouse_sequence with horizontal wheel step.
        provider
            .send_mouse_sequence(
                "tl-mac-1",
                &[MouseStep::new(
                    vec![
                        MouseInputEvent::Button {
                            button: MouseButton::WheelRight,
                            down: true,
                        },
                        MouseInputEvent::Button {
                            button: MouseButton::WheelRight,
                            down: false,
                        },
                    ],
                    None,
                )],
            )
            .await
            .unwrap();

        // 3. Provider::execute_guest_act with Sleep + Click + Key + visual settle + screenshot.
        let resp = provider
            .execute_guest_act(
                "tl-mac-1",
                &GuestActRequest {
                    steps: vec![
                        GuestActStep::Click {
                            x: Some(10),
                            y: Some(6),
                            target_ref: None,
                            epoch: None,
                            modifiers: Vec::new(),
                        },
                        GuestActStep::Sleep { ms: 5 },
                        GuestActStep::Key {
                            keys: vec!["Return".into()],
                            delay_ms: Some(0),
                        },
                    ],
                    settle: Some(SettleOptions {
                        grace_ms: Some(10),
                        poll_ms: Some(10),
                        stable_ms: Some(25),
                        timeout_ms: Some(500),
                        threshold: Some(0.002),
                    }),
                    include_screenshot: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.steps_executed, 3);
        assert_eq!(resp.failed_step, None);
        assert_eq!(resp.error, None);
        let settle = resp.settle.expect("settle report expected");
        assert!(settle.settled);
        assert_eq!(
            settle.changed_bbox,
            Some(CropRegion {
                x: 5,
                y: 4,
                w: 10,
                h: 5,
            })
        );
        let meta = resp.screenshot_meta.expect("screenshot_meta expected");
        assert_eq!((meta.width, meta.height), (40, 20));
        let png = base64::engine::general_purpose::STANDARD
            .decode(resp.screenshot_base64.expect("screenshot_base64 expected"))
            .unwrap();
        assert_eq!(lab_core::mouse::png_dimensions(&png), Some((40, 20)));

        // 4. Fail-fast on invalid step stops before later steps.
        let fail_resp = provider
            .execute_guest_act(
                "tl-mac-1",
                &GuestActRequest {
                    steps: vec![
                        GuestActStep::Sleep { ms: 1 },
                        GuestActStep::Click {
                            x: None,
                            y: None,
                            target_ref: Some("ref_stale".into()),
                            epoch: Some(1),
                            modifiers: Vec::new(),
                        },
                        GuestActStep::Key {
                            keys: vec!["a".into()],
                            delay_ms: None,
                        },
                    ],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(fail_resp.steps_executed, 1);
        assert_eq!(fail_resp.failed_step, Some(1));
        assert!(fail_resp.error.is_some());

        provider.stop("tl-mac-1", false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        let keys = recorded_keys.lock().unwrap();
        assert_eq!(
            *keys,
            vec![
                (true, x11::CONTROL_L),
                (false, x11::CONTROL_L),
                (true, x11::RETURN),
                (false, x11::RETURN),
            ]
        );
        let ptrs = recorded_ptrs.lock().unwrap();
        assert!(
            ptrs.iter()
                .any(|&(mask, _, _)| mask == button_mask::WHEEL_RIGHT)
        );
        assert!(
            ptrs.iter()
                .any(|&(mask, x, y)| mask == button_mask::LEFT && x == 10 && y == 6)
        );
    }
}
