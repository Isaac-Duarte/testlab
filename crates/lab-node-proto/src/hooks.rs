//! Platform-agnostic worker adapter traits and RPC context types implemented by hypervisor
//! crates (`lab-libvirt`, `lab-tart`) and driven by `lab-node-worker`.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    ApplyUpdateAck, CdromSlot, ConsoleProtocol, ConsoleScope, EvictCacheResponse, MachineExport,
    NodeCapacity, NodeDoctorResponse, Provider, StagedUpdateInfo, WorkerUpdateBootReport,
};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ip::is_disallowed_guest_ip;
use crate::protocol::{
    ArtifactRef, ImageRef, NodeCapabilities, NodeMessage, RemoteCreateSpec, RpcError, UploadGrant,
    UploadedArtifact, WsFrame,
};
use crate::util::{send_json, try_send_json};

const CONSOLE_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Host hardware capacity and dynamic capability probe implemented by each worker platform.
#[async_trait]
pub trait NodeMetricsProbe: Send + Sync {
    /// Sample current hardware capacity (CPU, RAM, disk, running VM count, cached images).
    async fn sample_capacity(&self, effective_max_vms: Option<u32>) -> NodeCapacity;

    /// Probe dynamic runtime capabilities (e.g. `CAP_NET_ADMIN` for `net_slow_tc`).
    async fn probe_capabilities(&self) -> NodeCapabilities {
        NodeCapabilities::default()
    }
}

/// SSRF-safe console target dialer on the worker node (§3.3).
///
/// The controller never passes `(host, port)`. Implementations verify VM ownership and resolve
/// the authoritative local graphics listener or guest IP/port directly from hypervisor state.
#[async_trait]
pub trait ConsoleDialer: Send + Sync {
    /// Resolve and dial the authoritative console TCP socket for `(backend_ref, protocol)`.
    async fn dial_console(
        &self,
        backend_ref: &str,
        protocol: ConsoleProtocol,
    ) -> Result<TcpStream, RpcError>;
}

/// Default [`ConsoleDialer`] that resolves console endpoints strictly from `Provider::consoles`,
/// verifies `HostLoopback` targets are loopback-only, and dials the authoritative socket.
pub struct ProviderConsoleDialer {
    provider: Arc<dyn Provider>,
}

impl ProviderConsoleDialer {
    /// Construct a [`ProviderConsoleDialer`] backed by `provider`.
    pub fn new(provider: Arc<dyn Provider>) -> Self {
        Self { provider }
    }
}

#[async_trait]
impl ConsoleDialer for ProviderConsoleDialer {
    async fn dial_console(
        &self,
        backend_ref: &str,
        protocol: ConsoleProtocol,
    ) -> Result<TcpStream, RpcError> {
        let endpoints = self
            .provider
            .consoles(backend_ref)
            .await
            .map_err(RpcError::from)?;
        let ep = endpoints
            .into_iter()
            .find(|e| e.protocol == protocol)
            .ok_or_else(|| {
                RpcError::conflict(
                    format!("{backend_ref} has no active {protocol:?} console endpoint"),
                    Some("Ensure the machine is running and supports this console protocol."),
                )
            })?;

        let ip: IpAddr = ep.host.parse().map_err(|_| {
            RpcError::invalid(
                format!("Hypervisor reported non-IP console host {:?}", ep.host),
                None,
            )
        })?;
        match ep.scope {
            ConsoleScope::HostLoopback => {
                let is_loopback = match ip {
                    IpAddr::V4(v4) => v4.is_loopback(),
                    IpAddr::V6(v6) => {
                        v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
                    }
                };
                if !is_loopback {
                    return Err(RpcError::invalid(
                        "Refusing to dial non-loopback HostLoopback console endpoint",
                        None,
                    ));
                }
            }
            ConsoleScope::GuestNetwork => {
                if is_disallowed_guest_ip(ip) {
                    return Err(RpcError::invalid(
                        format!("Refusing to dial disallowed GuestNetwork console IP {ip}"),
                        None,
                    ));
                }
            }
        }

        let addr = SocketAddr::new(ip, ep.port);
        match tokio::time::timeout(CONSOLE_DIAL_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                Ok(stream)
            }
            Ok(Err(e)) => Err(RpcError::backend(
                format!("Couldn't connect to console socket for {backend_ref}: {e}"),
                None,
            )),
            Err(_) => Err(RpcError::timeout(
                format!("Timed out connecting to console socket for {backend_ref}"),
                None,
            )),
        }
    }
}

/// Handshake metadata delivered by `labd` in [`NodeMessage::Welcome`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeInfo {
    pub labd_instance_id: String,
    pub effective_max_vms: Option<u32>,
    pub memory_reserve_mib: u64,
    pub artifact_chunk_bytes: u64,
    pub artifact_storage_origin: Option<String>,
}

/// Cooperative cancellation and live progress/log streaming handle for an in-flight worker RPC.
#[derive(Clone)]
pub struct RpcContext {
    rpc_id: u64,
    control_tx: mpsc::Sender<WsFrame>,
    cancel: CancellationToken,
}

impl RpcContext {
    /// Construct an [`RpcContext`] bound to an active RPC correlation ID, outbound control lane,
    /// and cancellation token.
    pub const fn new(
        rpc_id: u64,
        control_tx: mpsc::Sender<WsFrame>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            rpc_id,
            control_tx,
            cancel,
        }
    }

    /// RPC correlation identifier.
    pub const fn rpc_id(&self) -> u64 {
        self.rpc_id
    }

    /// Cancellation token tripped by `NodeMessage::RpcCancel` or session disconnect.
    pub const fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Returns `true` if cancellation was requested for this RPC.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Emit a streaming [`NodeMessage::RpcProgress`] (`0.0..=1.0`) update to `labd`.
    pub async fn progress(&self, progress: f32) {
        let _ = send_json(
            &self.control_tx,
            &NodeMessage::RpcProgress {
                id: self.rpc_id,
                progress: progress.clamp(0.0, 1.0),
            },
        )
        .await;
    }

    /// Best-effort non-blocking progress emit for synchronous [`lab_core::ProgressFn`] callbacks.
    pub fn try_progress(&self, progress: f32) {
        try_send_json(
            &self.control_tx,
            &NodeMessage::RpcProgress {
                id: self.rpc_id,
                progress: progress.clamp(0.0, 1.0),
            },
        );
    }

    /// Emit a streaming [`NodeMessage::RpcLog`] line to `labd`.
    pub async fn log(&self, message: impl Into<String>) {
        let _ = send_json(
            &self.control_tx,
            &NodeMessage::RpcLog {
                id: self.rpc_id,
                message: message.into(),
            },
        )
        .await;
    }

    /// Best-effort non-blocking log emit.
    pub fn try_log(&self, message: impl Into<String>) {
        try_send_json(
            &self.control_tx,
            &NodeMessage::RpcLog {
                id: self.rpc_id,
                message: message.into(),
            },
        );
    }
}

/// Optional worker hooks for `Welcome` initialization (e.g. ADR-0003 `labd_instance_id` binding),
/// distributed artifact operations, and custom progress/cancellation-aware creation.
#[async_trait]
pub trait NodeHooks: Send + Sync {
    /// Called immediately after receiving `Welcome` and before any RPC is dispatched.
    ///
    /// Returning `Err` aborts the session before admitting hypervisor RPCs.
    async fn on_welcome(&self, _welcome: &WelcomeInfo) -> Result<(), RpcError> {
        Ok(())
    }

    /// Called instead of [`Self::on_welcome`] when `Welcome.update_only == true`.
    ///
    /// Hypervisor providers remain ADR-0003 gated in update-only sessions; only update RPCs,
    /// `Doctor`, and `Heartbeat` are admitted.
    async fn on_welcome_update_only(
        &self,
        _protocol_version: u32,
        _controller_version: Option<&str>,
    ) -> Result<(), RpcError> {
        Ok(())
    }

    /// Optional dynamic boot update report included in `Hello.update_report` (e.g.
    /// `PendingVerification` or `RolledBack` read from `<data_dir>/updates/`).
    async fn boot_update_report(&self) -> Option<WorkerUpdateBootReport> {
        None
    }

    /// Best-effort notification when a WebSocket connect or handshake attempt fails.
    ///
    /// `transient` is `true` for transport/5xx/rate-limit outages (e.g. concurrent `labd`
    /// restart) and `false` for hard authentication or protocol rejections.
    async fn on_connect_error(&self, _transient: bool, _error: &str) {}

    /// Optional custom handler for `NodeRpcOp::Create` (e.g. resolving `ImageRef::Artifact` and
    /// building `SeedSpec` locally with progress/logs/cancellation). Return `Ok(None)` to fall
    /// back to `Provider::create`.
    async fn create_remote(
        &self,
        _spec: &RemoteCreateSpec,
        _ctx: &RpcContext,
    ) -> Result<Option<String>, RpcError> {
        Ok(None)
    }

    /// Optional custom handler for `NodeRpcOp::AttachMedia` (e.g. resolving `ImageRef::Artifact`
    /// into the worker's local artifact cache before calling `MediaProvider::attach_media`).
    /// Return `Ok(None)` to fall back to local path resolution + `provider.require_media()`.
    async fn attach_media_remote(
        &self,
        _backend_ref: &str,
        _media: &ImageRef,
        _target_dev: Option<&str>,
        _ctx: &RpcContext,
    ) -> Result<Option<CdromSlot>, RpcError> {
        Ok(None)
    }

    async fn ensure_image(&self, _image: &ImageRef, _ctx: &RpcContext) -> Result<(), RpcError> {
        Err(RpcError::unsupported("Image cache pre-warming", None))
    }

    /// Best-effort eviction of a single content-addressed image `sha256` from the worker's
    /// local artifact cache. Returns `Ok(true)` when no cache file for `sha256` remains on disk
    /// (evicted now or already absent), or `Ok(false)` when skipped because the entry is locked
    /// or still referenced by a VM backing chain.
    async fn evict_image(&self, _sha256: &str, _ctx: &RpcContext) -> Result<bool, RpcError> {
        Err(RpcError::unsupported("Targeted image cache eviction", None))
    }

    /// Run host diagnostic checks on this worker node (`NodeRpcOp::Doctor`).
    async fn doctor(&self, _ctx: &RpcContext) -> Result<NodeDoctorResponse, RpcError> {
        Err(RpcError::unsupported("Remote node diagnostics", None))
    }

    /// Evict specific SHA-256 digests and/or all unused cached artifacts from this worker's
    /// local artifact cache (`NodeRpcOp::EvictCache`).
    async fn evict_cache(
        &self,
        _sha256s: &[String],
        _all_unused: bool,
        _ctx: &RpcContext,
    ) -> Result<EvictCacheResponse, RpcError> {
        Err(RpcError::unsupported("Artifact cache eviction", None))
    }

    async fn flatten_and_upload(
        &self,
        _backend_ref: &str,
        _upload: &UploadGrant,
        _ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        Err(RpcError::unsupported(
            "Distributed flatten and upload",
            None,
        ))
    }

    async fn export_and_upload(
        &self,
        _backend_ref: &str,
        _upload: &UploadGrant,
        _ctx: &RpcContext,
    ) -> Result<UploadedArtifact, RpcError> {
        Err(RpcError::unsupported("Distributed archive export", None))
    }

    async fn import_from_artifact(
        &self,
        _export: &MachineExport,
        _artifact: &ArtifactRef,
        _base_image: Option<&ImageRef>,
        _ctx: &RpcContext,
    ) -> Result<String, RpcError> {
        Err(RpcError::unsupported("Distributed archive import", None))
    }

    /// Download and cryptographically verify a target `lab-node` binary into staging
    /// (`NodeRpcOp::StageUpdate`). Implementations stream progress/logs and observe cancellation
    /// via `ctx`.
    async fn stage_update(
        &self,
        _update_id: Uuid,
        _target_version: &str,
        _retry_failed: bool,
        _ctx: &RpcContext,
    ) -> Result<StagedUpdateInfo, RpcError> {
        Err(RpcError::unsupported("Remote worker node updates", None))
    }

    /// Atomically swap the verified staged binary and schedule a worker service restart
    /// (`NodeRpcOp::ApplyUpdate`).
    async fn apply_update(
        &self,
        _update_id: Uuid,
        _target_version: &str,
        _expected_sha256: &str,
        _restart_delay_ms: u64,
        _ctx: &RpcContext,
    ) -> Result<ApplyUpdateAck, RpcError> {
        Err(RpcError::unsupported("Remote worker node updates", None))
    }

    /// Confirm Level 2 controller health verification succeeded so rollback backups can be removed
    /// (`NodeRpcOp::ConfirmUpdate`).
    async fn confirm_update(&self, _update_id: Uuid, _ctx: &RpcContext) -> Result<(), RpcError> {
        Err(RpcError::unsupported("Remote worker node updates", None))
    }

    /// Trigger immediate rollback to `.lab-node.prev` after a failed Level 2 verification
    /// (`NodeRpcOp::RollbackUpdate`).
    async fn rollback_update(
        &self,
        _update_id: Uuid,
        _reason: &str,
        _ctx: &RpcContext,
    ) -> Result<(), RpcError> {
        Err(RpcError::unsupported("Remote worker node updates", None))
    }
}

/// Default no-op [`NodeHooks`] implementation.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultNodeHooks;

#[async_trait]
impl NodeHooks for DefaultNodeHooks {}

/// Optional standalone handler for `NodeRpcOp::Doctor`, attachable directly to `NodeClient`
/// without wrapping [`NodeHooks`] in a forwarding layer.
#[async_trait]
pub trait DoctorHook: Send + Sync {
    /// Run host diagnostic checks on this worker node.
    async fn doctor(&self, ctx: &RpcContext) -> Result<NodeDoctorResponse, RpcError>;
}

/// Optional standalone handler for Protocol v2 remote worker self-updates, attachable directly to
/// `NodeClient` without forwarding unrelated [`NodeHooks`] methods.
#[async_trait]
pub trait UpdateHook: Send + Sync {
    /// Called on every successful `Welcome` handshake (normal or `update_only`).
    async fn on_welcome(&self) {}

    /// Optional boot update report included in `Hello.update_report`.
    async fn boot_update_report(&self) -> Option<WorkerUpdateBootReport> {
        None
    }

    /// Best-effort notification when a WebSocket connect or handshake attempt fails.
    async fn on_connect_error(&self, _transient: bool, _error: &str) {}

    /// Stage and cryptographically verify a target `lab-node` binary (`NodeRpcOp::StageUpdate`).
    async fn stage_update(
        &self,
        update_id: Uuid,
        target_version: &str,
        retry_failed: bool,
        ctx: &RpcContext,
    ) -> Result<StagedUpdateInfo, RpcError>;

    /// Atomically swap the verified staged binary and schedule restart (`NodeRpcOp::ApplyUpdate`).
    async fn apply_update(
        &self,
        update_id: Uuid,
        target_version: &str,
        expected_sha256: &str,
        restart_delay_ms: u64,
        ctx: &RpcContext,
    ) -> Result<ApplyUpdateAck, RpcError>;

    /// Confirm Level 2 controller health verification succeeded (`NodeRpcOp::ConfirmUpdate`).
    async fn confirm_update(&self, update_id: Uuid, ctx: &RpcContext) -> Result<(), RpcError>;

    /// Trigger immediate rollback to `.lab-node.prev` (`NodeRpcOp::RollbackUpdate`).
    async fn rollback_update(
        &self,
        update_id: Uuid,
        reason: &str,
        ctx: &RpcContext,
    ) -> Result<(), RpcError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::{
        ConsoleEndpoint, CreateSpec, DiscoveredMachine, LabError, LabResult, MachineState,
        ProviderKind,
    };

    struct StaticConsoleProvider {
        endpoints: Vec<ConsoleEndpoint>,
    }

    #[async_trait]
    impl Provider for StaticConsoleProvider {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Libvirt
        }
        async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
            Ok(vec![])
        }
        async fn state(&self, _r: &str) -> LabResult<MachineState> {
            Ok(MachineState::Running)
        }
        async fn create(&self, _spec: &CreateSpec) -> LabResult<String> {
            Err(LabError::unsupported("create"))
        }
        async fn start(&self, _r: &str) -> LabResult<()> {
            Err(LabError::unsupported("start"))
        }
        async fn stop(&self, _r: &str, _f: bool) -> LabResult<()> {
            Err(LabError::unsupported("stop"))
        }
        async fn reboot(&self, _r: &str) -> LabResult<()> {
            Err(LabError::unsupported("reboot"))
        }
        async fn delete(&self, _r: &str) -> LabResult<()> {
            Err(LabError::unsupported("delete"))
        }
        async fn consoles(&self, _r: &str) -> LabResult<Vec<ConsoleEndpoint>> {
            Ok(self.endpoints.clone())
        }
        async fn ip_address(&self, _r: &str) -> LabResult<Option<String>> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn provider_console_dialer_rejects_disallowed_guest_network_ips() {
        for bad_ip in [
            "127.0.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0.0.0.0",
        ] {
            let provider = Arc::new(StaticConsoleProvider {
                endpoints: vec![ConsoleEndpoint {
                    protocol: ConsoleProtocol::Ssh,
                    host: bad_ip.to_owned(),
                    port: 22,
                    username: None,
                    password: None,
                    scope: ConsoleScope::GuestNetwork,
                }],
            });
            let dialer = ProviderConsoleDialer::new(provider);
            let err = dialer
                .dial_console("vm-1", ConsoleProtocol::Ssh)
                .await
                .unwrap_err();
            assert_eq!(
                err.code,
                crate::protocol::RpcErrorCode::Invalid,
                "expected Invalid for guest IP {bad_ip}, got {err:?}"
            );
        }
    }
}
