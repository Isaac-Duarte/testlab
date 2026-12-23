//! Generic [`lab_core::Provider`] implementation backed by any connected worker [`NodeSession`].
//!
//! Works identically across Linux KVM/libvirt and Apple Silicon macOS Tart workers, returning
//! purely logical console endpoints from [`Provider::consoles`] so callers bind [`TcpBridge`]
//! lazily only for the chosen console protocol.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    ArchiveProvider, BatteryConfig, BatteryProvider, CdromSlot, CloneSpec, ConsoleEndpoint,
    ConsoleProtocol, CreateSpec, CuaProvider, DiscoveredMachine, DisplayGeometry, DomainSample,
    ExecOutput, GuestActRequest, GuestActResponse, GuestProvider, HostWifiAdapter, KeyAction,
    KeyChordStep, LabError, LabResult, MachineExport, MachineOpsProvider, MachineState,
    MachineWifiAttachment, MediaProvider, MouseStep, NetworkPlan, NetworkProvider, NicInfo,
    ProgressFn, Provider, ProviderKind, Resources, Snapshot, SnapshotProvider, ThermalConfig,
    ThermalProvider, WifiProvider,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::bridge::TcpBridge;
use crate::session::{NodeSession, RpcOptions, StreamEvent};
use lab_node_proto::protocol::{
    ArtifactRef, DEFAULT_MAX_PULL_FILE_BYTES, DEFAULT_MAX_SCREENSHOT_BYTES, ImageRef,
    MAX_STREAM_CHUNK_BYTES, NodeRpcOp, NodeRpcResult, RemoteCreateSpec, RpcError, StreamTarget,
    UploadGrant, UploadedArtifact,
};

const QUICK_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const CREATE_RPC_TIMEOUT: Duration = Duration::from_mins(30);
const CLONE_RPC_TIMEOUT: Duration = Duration::from_secs(180);
const START_RPC_TIMEOUT: Duration = Duration::from_secs(90);
const HIBERNATE_RPC_TIMEOUT: Duration = Duration::from_secs(180);
const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(60);
const ARTIFACT_RPC_TIMEOUT: Duration = Duration::from_mins(60);
const FILE_STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const FILE_TRANSFER_TIMEOUT: Duration = Duration::from_mins(15);
const SCREENSHOT_STREAM_TIMEOUT: Duration = Duration::from_secs(60);
const GUEST_ACT_RPC_TIMEOUT: Duration = Duration::from_secs(90);

macro_rules! call_expect {
    ($self:expr, $op:expr, $timeout:expr, $opts:expr, Unit) => {{
        let op = $op;
        let name = op.op_name();
        match $self.session.call_with_options(op, $timeout, $opts).await? {
            NodeRpcResult::Unit => Ok(()),
            other => Err($self.unexpected_reply(name, &other)),
        }
    }};
    ($self:expr, $op:expr, $timeout:expr, $opts:expr, $variant:ident) => {{
        let op = $op;
        let name = op.op_name();
        match $self.session.call_with_options(op, $timeout, $opts).await? {
            NodeRpcResult::$variant(val) => Ok(val),
            other => Err($self.unexpected_reply(name, &other)),
        }
    }};
    ($self:expr, $op:expr, $timeout:expr, $variant:ident) => {
        call_expect!($self, $op, $timeout, RpcOptions::default(), $variant)
    };
}

/// Provider-agnostic [`Provider`] driving any remote compute worker over [`NodeSession`].
#[derive(Clone)]
pub struct RemoteProvider {
    session: Arc<NodeSession>,
    provider_kind: ProviderKind,
    stop_timeout_secs: u64,
    max_pull_file_bytes: u64,
}

impl RemoteProvider {
    /// Construct a new [`RemoteProvider`] backed by `session`.
    pub fn new(
        session: Arc<NodeSession>,
        provider_kind: ProviderKind,
        stop_timeout_secs: u64,
    ) -> Self {
        Self {
            session,
            provider_kind,
            stop_timeout_secs: stop_timeout_secs.max(5),
            max_pull_file_bytes: DEFAULT_MAX_PULL_FILE_BYTES,
        }
    }

    /// Override the default byte cap passed in `StreamTarget::PullFile { max_bytes }`.
    #[must_use]
    pub const fn with_max_pull_file_bytes(mut self, max_bytes: u64) -> Self {
        self.max_pull_file_bytes = max_bytes;
        self
    }

    /// Access the underlying [`NodeSession`].
    pub const fn session(&self) -> &Arc<NodeSession> {
        &self.session
    }

    /// Lazily bind a single-use loopback [`TcpBridge`] for `backend_ref` + `protocol`.
    pub async fn bind_console_bridge(
        &self,
        backend_ref: &str,
        protocol: ConsoleProtocol,
        accept_timeout: Duration,
    ) -> LabResult<u16> {
        TcpBridge::bind(
            self.session.clone(),
            backend_ref.to_owned(),
            protocol,
            accept_timeout,
        )
        .await
    }

    /// Pull a guest file with an explicit byte cap (`StreamTarget::PullFile { max_bytes }`).
    pub async fn pull_file_bounded(
        &self,
        backend_ref: &str,
        guest_path: &str,
        local: &Path,
        max_bytes: u64,
    ) -> LabResult<u64> {
        let mut stream = self
            .session
            .open_stream(
                StreamTarget::PullFile {
                    backend_ref: backend_ref.to_owned(),
                    guest_path: guest_path.to_owned(),
                    max_bytes,
                },
                FILE_STREAM_OPEN_TIMEOUT,
            )
            .await?;

        let mut file = tokio::fs::File::create(local).await.map_err(|e| {
            LabError::backend(
                format!("Couldn't create local file {}: {e}", local.display()),
                None,
            )
        })?;

        let mut written = 0u64;
        let res = tokio::time::timeout(FILE_TRANSFER_TIMEOUT, async {
            while let Some(ev) = stream.recv().await {
                match ev {
                    StreamEvent::Data(bytes) => {
                        let next_written = written.saturating_add(bytes.len() as u64);
                        if next_written > max_bytes {
                            let msg = format!(
                                "Guest file {guest_path} exceeded the {max_bytes} byte pull limit"
                            );
                            stream
                                .close(Some(RpcError::invalid(msg.clone(), None)))
                                .await;
                            return Err(LabError::invalid(
                                msg,
                                Some("Pull a smaller file or increase max_bytes."),
                            ));
                        }
                        file.write_all(&bytes).await.map_err(|e| {
                            LabError::backend(
                                format!("Error writing {}: {e}", local.display()),
                                None,
                            )
                        })?;
                        written = next_written;
                    }
                    StreamEvent::Fin => {}
                    StreamEvent::Close {
                        bytes_transferred,
                        error,
                    } => {
                        return match error {
                            Some(err) => Err(err.into_lab_error()),
                            None => Ok(bytes_transferred.unwrap_or(written)),
                        };
                    }
                }
            }
            Err(LabError::backend(
                format!(
                    "Node '{}' closed file pull stream unexpectedly",
                    self.session.node_id()
                ),
                None,
            ))
        })
        .await;

        match res {
            Ok(Ok(total)) => {
                file.flush().await.map_err(|e| {
                    LabError::backend(format!("Error flushing {}: {e}", local.display()), None)
                })?;
                Ok(total)
            }
            Ok(Err(e)) => {
                let _ = tokio::fs::remove_file(local).await;
                Err(e)
            }
            Err(_) => {
                let _ = tokio::fs::remove_file(local).await;
                Err(LabError::backend(
                    format!(
                        "Timed out pulling file from guest on node '{}'",
                        self.session.node_id()
                    ),
                    None,
                ))
            }
        }
    }

    /// Create a machine using a full Protocol v2 [`RemoteCreateSpec`] with streaming callbacks.
    pub async fn create_remote(
        &self,
        spec: RemoteCreateSpec,
        opts: RpcOptions<'_>,
    ) -> LabResult<String> {
        call_expect!(
            self,
            NodeRpcOp::Create { spec },
            CREATE_RPC_TIMEOUT,
            opts,
            String
        )
    }

    /// Pre-warm an image into the worker node's local cache.
    pub async fn ensure_image(&self, image: ImageRef, opts: RpcOptions<'_>) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::EnsureImage { image },
            ARTIFACT_RPC_TIMEOUT,
            opts,
            Unit
        )
    }

    /// Best-effort targeted eviction of a single content-addressed image `sha256` from the
    /// worker's local artifact cache.
    pub async fn evict_image(&self, sha256: &str) -> LabResult<bool> {
        self.session.evict_image(sha256, QUICK_RPC_TIMEOUT).await
    }

    /// Flatten a stopped VM's system disk on the worker and upload it under `upload`.
    pub async fn flatten_and_upload(
        &self,
        backend_ref: &str,
        upload: UploadGrant,
        opts: RpcOptions<'_>,
    ) -> LabResult<UploadedArtifact> {
        call_expect!(
            self,
            NodeRpcOp::FlattenAndUpload {
                backend_ref: backend_ref.to_owned(),
                upload,
            },
            ARTIFACT_RPC_TIMEOUT,
            opts,
            Uploaded
        )
    }

    /// Export a stopped VM archive bundle on the worker and upload it under `upload`.
    pub async fn export_and_upload(
        &self,
        backend_ref: &str,
        upload: UploadGrant,
        opts: RpcOptions<'_>,
    ) -> LabResult<UploadedArtifact> {
        call_expect!(
            self,
            NodeRpcOp::ExportAndUpload {
                backend_ref: backend_ref.to_owned(),
                upload,
            },
            ARTIFACT_RPC_TIMEOUT,
            opts,
            Uploaded
        )
    }

    /// Restore an archived VM onto this worker node from a content-addressed artifact.
    pub async fn import_from_artifact(
        &self,
        export: MachineExport,
        artifact: ArtifactRef,
        base_image: Option<ImageRef>,
        opts: RpcOptions<'_>,
    ) -> LabResult<String> {
        call_expect!(
            self,
            NodeRpcOp::ImportFromArtifact {
                export,
                artifact,
                base_image,
            },
            ARTIFACT_RPC_TIMEOUT,
            opts,
            String
        )
    }

    /// Attach or swap an ISO [`ImageRef`] into a CD-ROM slot on this worker node with streaming
    /// progress, logs, and cancellation.
    pub async fn attach_media_remote(
        &self,
        backend_ref: &str,
        media: ImageRef,
        target_dev: Option<&str>,
        opts: RpcOptions<'_>,
    ) -> LabResult<CdromSlot> {
        call_expect!(
            self,
            NodeRpcOp::AttachMedia {
                backend_ref: backend_ref.to_owned(),
                media,
                target_dev: target_dev.map(str::to_owned),
            },
            ARTIFACT_RPC_TIMEOUT,
            opts,
            MediaSlot
        )
    }

    fn unexpected_reply(&self, op: &str, got: &NodeRpcResult) -> LabError {
        LabError::backend(
            format!(
                "Unexpected reply from node '{}' for {op}: {got:?}",
                self.session.node_id()
            ),
            None,
        )
    }
}

#[async_trait]
impl Provider for RemoteProvider {
    fn kind(&self) -> ProviderKind {
        self.provider_kind
    }

    async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
        call_expect!(self, NodeRpcOp::List, QUICK_RPC_TIMEOUT, Machines)
    }

    async fn state(&self, backend_ref: &str) -> LabResult<MachineState> {
        call_expect!(
            self,
            NodeRpcOp::State {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            MachineState
        )
    }

    async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
        let remote = RemoteCreateSpec::from_create_spec(spec, self.provider_kind);
        self.create_remote(remote, RpcOptions::default()).await
    }

    async fn start(&self, backend_ref: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::Start {
                backend_ref: backend_ref.to_owned()
            },
            START_RPC_TIMEOUT,
            Unit
        )
    }

    async fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()> {
        let timeout_secs = if force { 10 } else { self.stop_timeout_secs };
        let rpc_timeout = Duration::from_secs(timeout_secs.saturating_add(15));
        call_expect!(
            self,
            NodeRpcOp::Stop {
                backend_ref: backend_ref.to_owned(),
                force,
                timeout_secs,
            },
            rpc_timeout,
            Unit
        )
    }

    async fn reboot(&self, backend_ref: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::Reboot {
                backend_ref: backend_ref.to_owned()
            },
            START_RPC_TIMEOUT,
            Unit
        )
    }

    async fn delete(&self, backend_ref: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::Delete {
                backend_ref: backend_ref.to_owned()
            },
            Duration::from_secs(120),
            Unit
        )
    }

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>> {
        call_expect!(
            self,
            NodeRpcOp::Consoles {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            Consoles
        )
    }

    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>> {
        call_expect!(
            self,
            NodeRpcOp::IpAddress {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            OptString
        )
    }

    async fn claim(&self, backend_ref: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::Claim {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            Unit
        )
    }

    async fn domain_stats(&self) -> LabResult<HashMap<String, DomainSample>> {
        call_expect!(self, NodeRpcOp::DomainStats, QUICK_RPC_TIMEOUT, DomainStats)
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
    fn as_archive(&self) -> Option<&dyn ArchiveProvider> {
        Some(self)
    }
    fn as_network(&self) -> Option<&dyn NetworkProvider> {
        Some(self)
    }
    fn as_media(&self) -> Option<&dyn MediaProvider> {
        Some(self)
    }
    fn as_thermal(&self) -> Option<&dyn ThermalProvider> {
        Some(self)
    }
    fn as_battery(&self) -> Option<&dyn BatteryProvider> {
        Some(self)
    }
    fn as_wifi(&self) -> Option<&dyn WifiProvider> {
        Some(self)
    }
}

#[async_trait]
impl SnapshotProvider for RemoteProvider {
    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>> {
        call_expect!(
            self,
            NodeRpcOp::Snapshots {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            Snapshots
        )
    }

    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::Snapshot {
                backend_ref: backend_ref.to_owned(),
                name: name.to_owned(),
                description: description.to_owned(),
            },
            Duration::from_secs(120),
            Unit
        )
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::Revert {
                backend_ref: backend_ref.to_owned(),
                name: name.to_owned(),
            },
            Duration::from_secs(120),
            Unit
        )
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::DeleteSnapshot {
                backend_ref: backend_ref.to_owned(),
                name: name.to_owned(),
            },
            Duration::from_secs(60),
            Unit
        )
    }
}

#[async_trait]
impl MachineOpsProvider for RemoteProvider {
    async fn hibernate(&self, backend_ref: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::Hibernate {
                backend_ref: backend_ref.to_owned()
            },
            HIBERNATE_RPC_TIMEOUT,
            Unit
        )
    }

    async fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::Resize {
                backend_ref: backend_ref.to_owned(),
                resources: resources.clone(),
            },
            Duration::from_secs(60),
            Unit
        )
    }

    async fn clone_machine(&self, spec: &CloneSpec, progress: ProgressFn<'_>) -> LabResult<String> {
        let opts = RpcOptions {
            on_progress: Some(progress),
            on_log: None,
            cancel: None,
        };
        call_expect!(
            self,
            NodeRpcOp::Clone { spec: spec.clone() },
            CLONE_RPC_TIMEOUT,
            opts,
            String
        )
    }
}

#[async_trait]
impl GuestProvider for RemoteProvider {
    async fn guest_ping(&self, backend_ref: &str) -> LabResult<bool> {
        call_expect!(
            self,
            NodeRpcOp::GuestPing {
                backend_ref: backend_ref.to_owned()
            },
            Duration::from_secs(15),
            Bool
        )
    }

    async fn sync_time(&self, backend_ref: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::SyncTime {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            Unit
        )
    }

    async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        timeout: Option<Duration>,
    ) -> LabResult<ExecOutput> {
        let timeout = timeout.unwrap_or(DEFAULT_EXEC_TIMEOUT);
        let timeout_secs = timeout.as_secs().max(1);
        let rpc_timeout = timeout.saturating_add(Duration::from_secs(15));
        call_expect!(
            self,
            NodeRpcOp::Exec {
                backend_ref: backend_ref.to_owned(),
                program: program.to_owned(),
                args: args.to_vec(),
                timeout_secs,
            },
            rpc_timeout,
            Exec
        )
    }

    async fn push_file(&self, backend_ref: &str, local: &Path, guest_path: &str) -> LabResult<u64> {
        let mut file = tokio::fs::File::open(local).await.map_err(|e| {
            LabError::backend(
                format!("Couldn't open local file {}: {e}", local.display()),
                None,
            )
        })?;
        let size_bytes = file
            .metadata()
            .await
            .map_err(|e| {
                LabError::backend(
                    format!("Couldn't stat local file {}: {e}", local.display()),
                    None,
                )
            })?
            .len();

        let mut stream = self
            .session
            .open_stream(
                StreamTarget::PushFile {
                    backend_ref: backend_ref.to_owned(),
                    guest_path: guest_path.to_owned(),
                    size_bytes,
                },
                FILE_STREAM_OPEN_TIMEOUT,
            )
            .await?;

        let done = tokio::time::timeout(FILE_TRANSFER_TIMEOUT, async {
            let mut buf = vec![0u8; MAX_STREAM_CHUNK_BYTES];
            let mut sent = 0u64;
            loop {
                let n = file.read(&mut buf).await.map_err(|e| {
                    LabError::backend(format!("Error reading {}: {e}", local.display()), None)
                })?;
                if n == 0 {
                    break;
                }
                stream.send_chunk(&buf[..n]).await?;
                sent += n as u64;
            }
            stream.send_fin().await?;

            while let Some(ev) = stream.recv().await {
                if let StreamEvent::Close {
                    bytes_transferred,
                    error,
                } = ev
                {
                    return match error {
                        Some(err) => Err(err.into_lab_error()),
                        None => Ok(bytes_transferred.unwrap_or(sent)),
                    };
                }
            }
            Err(LabError::backend(
                format!(
                    "Node '{}' closed file push stream unexpectedly",
                    self.session.node_id()
                ),
                None,
            ))
        })
        .await;

        if let Ok(res) = done {
            res
        } else {
            stream
                .close(Some(RpcError::timeout("File push timed out", None)))
                .await;
            Err(LabError::backend(
                format!(
                    "Timed out pushing file to guest on node '{}'",
                    self.session.node_id()
                ),
                None,
            ))
        }
    }

    async fn pull_file(&self, backend_ref: &str, guest_path: &str, local: &Path) -> LabResult<u64> {
        self.pull_file_bounded(backend_ref, guest_path, local, self.max_pull_file_bytes)
            .await
    }
}

#[async_trait]
impl CuaProvider for RemoteProvider {
    async fn screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>> {
        let mut stream = self
            .session
            .open_stream(
                StreamTarget::Screenshot {
                    backend_ref: backend_ref.to_owned(),
                },
                SCREENSHOT_STREAM_TIMEOUT,
            )
            .await?;

        let mut png = Vec::new();
        let res = tokio::time::timeout(SCREENSHOT_STREAM_TIMEOUT, async {
            while let Some(ev) = stream.recv().await {
                match ev {
                    StreamEvent::Data(bytes) => {
                        let next_len = (png.len() as u64).saturating_add(bytes.len() as u64);
                        if next_len > DEFAULT_MAX_SCREENSHOT_BYTES {
                            let msg = format!(
                                "Screenshot exceeded the {DEFAULT_MAX_SCREENSHOT_BYTES} byte stream limit"
                            );
                            stream.close(Some(RpcError::invalid(msg.clone(), None))).await;
                            return Err(LabError::invalid(msg, None));
                        }
                        png.extend_from_slice(&bytes);
                    }
                    StreamEvent::Fin => {}
                    StreamEvent::Close { error, .. } => {
                        return match error {
                            Some(err) => Err(err.into_lab_error()),
                            None => Ok(png),
                        };
                    }
                }
            }
            Err(LabError::backend(
                format!(
                    "Node '{}' closed screenshot stream unexpectedly",
                    self.session.node_id()
                ),
                None,
            ))
        })
        .await;

        match res {
            Ok(inner) => inner,
            Err(_) => Err(LabError::backend(
                format!(
                    "Timed out streaming screenshot from node '{}'",
                    self.session.node_id()
                ),
                None,
            )),
        }
    }

    async fn send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::SendKey {
                backend_ref: backend_ref.to_owned(),
                keycodes: keycodes.to_vec(),
            },
            QUICK_RPC_TIMEOUT,
            Unit
        )
    }

    async fn send_key_sequence(
        &self,
        backend_ref: &str,
        steps: &[KeyChordStep],
        default_delay_ms: u32,
    ) -> LabResult<()> {
        let est_ms: u64 = steps
            .iter()
            .map(|s| {
                let hold = match s.action {
                    KeyAction::Hold { hold_ms } => u64::from(hold_ms),
                    _ => 0,
                };
                hold.saturating_add(u64::from(s.delay_ms.unwrap_or(default_delay_ms)))
            })
            .fold(0u64, u64::saturating_add);
        let timeout = QUICK_RPC_TIMEOUT.max(Duration::from_millis(est_ms.saturating_add(30_000)));
        call_expect!(
            self,
            NodeRpcOp::SendKeySequence {
                backend_ref: backend_ref.to_owned(),
                steps: steps.to_vec(),
                default_delay_ms,
            },
            timeout,
            Unit
        )
    }

    async fn send_mouse_sequence(&self, backend_ref: &str, steps: &[MouseStep]) -> LabResult<()> {
        let est_ms: u64 = steps
            .iter()
            .map(|s| u64::from(s.dwell_ms.unwrap_or(0)))
            .fold(0u64, u64::saturating_add);
        let timeout = QUICK_RPC_TIMEOUT.max(Duration::from_millis(est_ms.saturating_add(30_000)));
        call_expect!(
            self,
            NodeRpcOp::SendMouseSequence {
                backend_ref: backend_ref.to_owned(),
                steps: steps.to_vec(),
            },
            timeout,
            Unit
        )
    }

    async fn display_geometry(&self, backend_ref: &str) -> LabResult<DisplayGeometry> {
        call_expect!(
            self,
            NodeRpcOp::DisplayGeometry {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            DisplayGeometry
        )
    }

    async fn release_all_inputs(&self, backend_ref: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::ReleaseAllInputs {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            Unit
        )
    }

    async fn execute_guest_act(
        &self,
        backend_ref: &str,
        req: &GuestActRequest,
    ) -> LabResult<GuestActResponse> {
        let step_ms: u64 = req
            .steps
            .iter()
            .map(|step| match step {
                lab_core::GuestActStep::Sleep { ms } => u64::from(*ms),
                lab_core::GuestActStep::HoldKey { hold_ms, .. } => u64::from(*hold_ms),
                _ => 0,
            })
            .fold(0u64, u64::saturating_add);
        let settle_ms = req
            .settle
            .as_ref()
            .and_then(|s| s.timeout_ms)
            .map_or(0, u64::from);
        let est_timeout =
            Duration::from_millis(step_ms.saturating_add(settle_ms).saturating_add(30_000));
        let timeout = GUEST_ACT_RPC_TIMEOUT
            .max(est_timeout)
            .min(Duration::from_secs(300));
        call_expect!(
            self,
            NodeRpcOp::ExecuteGuestAct {
                backend_ref: backend_ref.to_owned(),
                req: req.clone(),
            },
            timeout,
            GuestAct
        )
    }
}

#[async_trait]
impl ArchiveProvider for RemoteProvider {
    async fn export_size(&self, backend_ref: &str) -> LabResult<u64> {
        call_expect!(
            self,
            NodeRpcOp::ExportSize {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            U64
        )
    }

    async fn remove_exported(&self, backend_ref: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::RemoveExported {
                backend_ref: backend_ref.to_owned()
            },
            Duration::from_secs(120),
            Unit
        )
    }

    async fn discard_export(&self, export: &MachineExport) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::DiscardExport {
                export: export.clone()
            },
            QUICK_RPC_TIMEOUT,
            Unit
        )
    }
}

#[async_trait]
impl NetworkProvider for RemoteProvider {
    async fn nic(&self, backend_ref: &str) -> LabResult<NicInfo> {
        call_expect!(
            self,
            NodeRpcOp::Nic {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            Nic
        )
    }

    async fn apply_network(&self, backend_ref: &str, plan: &NetworkPlan) -> LabResult<NicInfo> {
        call_expect!(
            self,
            NodeRpcOp::ApplyNetwork {
                backend_ref: backend_ref.to_owned(),
                plan: plan.clone(),
            },
            QUICK_RPC_TIMEOUT,
            Nic
        )
    }
}

#[async_trait]
impl MediaProvider for RemoteProvider {
    async fn list_media(&self, backend_ref: &str) -> LabResult<Vec<CdromSlot>> {
        call_expect!(
            self,
            NodeRpcOp::ListMedia {
                backend_ref: backend_ref.to_owned()
            },
            QUICK_RPC_TIMEOUT,
            MediaSlots
        )
    }

    async fn attach_media(
        &self,
        backend_ref: &str,
        iso_path: &str,
        target_dev: Option<&str>,
    ) -> LabResult<CdromSlot> {
        self.attach_media_remote(
            backend_ref,
            ImageRef::LocalPath {
                path: iso_path.to_owned(),
            },
            target_dev,
            RpcOptions::default(),
        )
        .await
    }

    async fn eject_media(
        &self,
        backend_ref: &str,
        target_dev: Option<&str>,
    ) -> LabResult<CdromSlot> {
        call_expect!(
            self,
            NodeRpcOp::EjectMedia {
                backend_ref: backend_ref.to_owned(),
                target_dev: target_dev.map(str::to_owned),
            },
            QUICK_RPC_TIMEOUT,
            MediaSlot
        )
    }
}

#[async_trait]
impl ThermalProvider for RemoteProvider {
    async fn thermal_state(&self, backend_ref: &str) -> LabResult<(bool, Option<ThermalConfig>)> {
        let op = NodeRpcOp::ThermalState {
            backend_ref: backend_ref.to_owned(),
        };
        let name = op.op_name();
        match self
            .session
            .call_with_options(op, QUICK_RPC_TIMEOUT, RpcOptions::default())
            .await?
        {
            NodeRpcResult::ThermalState {
                hardware_attached,
                config,
            } => Ok((hardware_attached, config)),
            other => Err(self.unexpected_reply(name, &other)),
        }
    }

    async fn apply_thermal(&self, backend_ref: &str, config: &ThermalConfig) -> LabResult<bool> {
        call_expect!(
            self,
            NodeRpcOp::ApplyThermal {
                backend_ref: backend_ref.to_owned(),
                config: config.clone(),
            },
            QUICK_RPC_TIMEOUT,
            Bool
        )
    }
}

#[async_trait]
impl BatteryProvider for RemoteProvider {
    async fn battery_state(&self, backend_ref: &str) -> LabResult<(bool, Option<BatteryConfig>)> {
        let op = NodeRpcOp::BatteryState {
            backend_ref: backend_ref.to_owned(),
        };
        let name = op.op_name();
        match self
            .session
            .call_with_options(op, QUICK_RPC_TIMEOUT, RpcOptions::default())
            .await?
        {
            NodeRpcResult::BatteryState {
                hardware_attached,
                config,
            } => Ok((hardware_attached, config)),
            other => Err(self.unexpected_reply(name, &other)),
        }
    }

    async fn apply_battery(&self, backend_ref: &str, config: &BatteryConfig) -> LabResult<bool> {
        call_expect!(
            self,
            NodeRpcOp::ApplyBattery {
                backend_ref: backend_ref.to_owned(),
                config: config.clone(),
            },
            QUICK_RPC_TIMEOUT,
            Bool
        )
    }
}

#[async_trait]
impl WifiProvider for RemoteProvider {
    async fn list_wifi_adapters(&self) -> LabResult<Vec<HostWifiAdapter>> {
        call_expect!(
            self,
            NodeRpcOp::ListWifiAdapters,
            QUICK_RPC_TIMEOUT,
            WifiAdapters
        )
    }

    async fn wifi_state(&self, backend_ref: &str) -> LabResult<Option<MachineWifiAttachment>> {
        call_expect!(
            self,
            NodeRpcOp::WifiState {
                backend_ref: backend_ref.to_owned(),
            },
            QUICK_RPC_TIMEOUT,
            WifiAttachment
        )
    }

    async fn attach_wifi(
        &self,
        backend_ref: &str,
        adapter_id: &str,
        expected_vendor_id: Option<&str>,
        expected_product_id: Option<&str>,
    ) -> LabResult<MachineWifiAttachment> {
        call_expect!(
            self,
            NodeRpcOp::AttachWifi {
                backend_ref: backend_ref.to_owned(),
                adapter_id: adapter_id.to_owned(),
                expected_vendor_id: expected_vendor_id.map(str::to_owned),
                expected_product_id: expected_product_id.map(str::to_owned),
            },
            QUICK_RPC_TIMEOUT,
            WifiAttached
        )
    }

    async fn detach_wifi(&self, backend_ref: &str) -> LabResult<()> {
        call_expect!(
            self,
            NodeRpcOp::DetachWifi {
                backend_ref: backend_ref.to_owned(),
            },
            QUICK_RPC_TIMEOUT,
            Unit
        )
    }
}
