//! [`lab_node::client`] adapters for Apple Silicon macOS Tart workers:
//! [`MacNodeMetricsProbe`], [`TartWelcomeHooks`], and [`TartConsoleDialer`].

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{ConsoleProtocol, NodeCapabilities, NodeCapacity};
use lab_node::client::{ConsoleDialer, NodeHooks, NodeMetricsProbe, RpcContext, WelcomeInfo};
use lab_node::protocol::{ImageRef, RpcError as NodeRpcError};
use tokio::net::TcpStream;

use super::LocalTartProvider;
use crate::node::metrics::HostMetrics;
use crate::node::runner::TartRunner;
use crate::{MAX_MACOS_CONCURRENT_VMS, RpcError as TartRpcError};

const CONSOLE_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

const fn tart_err_to_node(err: TartRpcError) -> NodeRpcError {
    err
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
