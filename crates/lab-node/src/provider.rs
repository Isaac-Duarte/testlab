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
    CloneSpec, ConsoleEndpoint, ConsoleProtocol, CreateSpec, DiscoveredMachine, DisplayGeometry,
    DomainSample, ExecOutput, GuestActRequest, GuestActResponse, KeyAction, KeyChordStep, LabError,
    LabResult, MachineExport, MachineState, MouseInputEvent, MouseStep, NetworkPlan, NicInfo,
    ProgressFn, Provider, ProviderKind, Resources, Snapshot,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::bridge::TcpBridge;
use crate::protocol::{
    ArtifactRef, DEFAULT_MAX_PULL_FILE_BYTES, DEFAULT_MAX_SCREENSHOT_BYTES, ImageRef,
    MAX_STREAM_CHUNK_BYTES, NodeRpcOp, NodeRpcResult, RemoteCreateSpec, StreamTarget, UploadGrant,
    UploadedArtifact,
};
use crate::session::{NodeSession, RpcOptions, StreamEvent};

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
                            stream
                                .close(Some(crate::protocol::RpcError::invalid(
                                    format!(
                                        "Guest file {guest_path} exceeded the {max_bytes} byte pull limit"
                                    ),
                                    None,
                                )))
                                .await;
                            return Err(LabError::invalid(
                                format!(
                                    "Guest file {guest_path} exceeded the {max_bytes} byte pull limit"
                                ),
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
        match self
            .session
            .call_with_options(NodeRpcOp::Create { spec }, CREATE_RPC_TIMEOUT, opts)
            .await?
        {
            NodeRpcResult::String(name) => Ok(name),
            other => Err(self.unexpected_reply("create", &other)),
        }
    }

    /// Pre-warm an image into the worker node's local cache.
    pub async fn ensure_image(&self, image: ImageRef, opts: RpcOptions<'_>) -> LabResult<()> {
        match self
            .session
            .call_with_options(NodeRpcOp::EnsureImage { image }, ARTIFACT_RPC_TIMEOUT, opts)
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("ensure_image", &other)),
        }
    }

    /// Flatten a stopped VM's system disk on the worker and upload it under `upload`.
    pub async fn flatten_and_upload(
        &self,
        backend_ref: &str,
        upload: UploadGrant,
        opts: RpcOptions<'_>,
    ) -> LabResult<UploadedArtifact> {
        match self
            .session
            .call_with_options(
                NodeRpcOp::FlattenAndUpload {
                    backend_ref: backend_ref.to_owned(),
                    upload,
                },
                ARTIFACT_RPC_TIMEOUT,
                opts,
            )
            .await?
        {
            NodeRpcResult::Uploaded(u) => Ok(u),
            other => Err(self.unexpected_reply("flatten_and_upload", &other)),
        }
    }

    /// Export a stopped VM archive bundle on the worker and upload it under `upload`.
    pub async fn export_and_upload(
        &self,
        backend_ref: &str,
        upload: UploadGrant,
        opts: RpcOptions<'_>,
    ) -> LabResult<UploadedArtifact> {
        match self
            .session
            .call_with_options(
                NodeRpcOp::ExportAndUpload {
                    backend_ref: backend_ref.to_owned(),
                    upload,
                },
                ARTIFACT_RPC_TIMEOUT,
                opts,
            )
            .await?
        {
            NodeRpcResult::Uploaded(u) => Ok(u),
            other => Err(self.unexpected_reply("export_and_upload", &other)),
        }
    }

    /// Restore an archived VM onto this worker node from a content-addressed artifact.
    pub async fn import_from_artifact(
        &self,
        export: MachineExport,
        artifact: ArtifactRef,
        base_image: Option<ImageRef>,
        opts: RpcOptions<'_>,
    ) -> LabResult<String> {
        match self
            .session
            .call_with_options(
                NodeRpcOp::ImportFromArtifact {
                    export,
                    artifact,
                    base_image,
                },
                ARTIFACT_RPC_TIMEOUT,
                opts,
            )
            .await?
        {
            NodeRpcResult::String(name) => Ok(name),
            other => Err(self.unexpected_reply("import_from_artifact", &other)),
        }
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
        match self
            .session
            .call(NodeRpcOp::List, QUICK_RPC_TIMEOUT)
            .await?
        {
            NodeRpcResult::Machines(ms) => Ok(ms),
            other => Err(self.unexpected_reply("list", &other)),
        }
    }

    async fn state(&self, backend_ref: &str) -> LabResult<MachineState> {
        match self
            .session
            .call(
                NodeRpcOp::State {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::MachineState(s) => Ok(s),
            other => Err(self.unexpected_reply("state", &other)),
        }
    }

    async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
        let remote = RemoteCreateSpec::from_create_spec(spec, self.provider_kind);
        self.create_remote(remote, RpcOptions::default()).await
    }

    async fn start(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::Start {
                    backend_ref: backend_ref.to_owned(),
                },
                START_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("start", &other)),
        }
    }

    async fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()> {
        let timeout_secs = if force { 10 } else { self.stop_timeout_secs };
        let rpc_timeout = Duration::from_secs(timeout_secs.saturating_add(15));
        match self
            .session
            .call(
                NodeRpcOp::Stop {
                    backend_ref: backend_ref.to_owned(),
                    force,
                    timeout_secs,
                },
                rpc_timeout,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("stop", &other)),
        }
    }

    async fn hibernate(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::Hibernate {
                    backend_ref: backend_ref.to_owned(),
                },
                HIBERNATE_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("hibernate", &other)),
        }
    }

    async fn discard_saved_state(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::DiscardSavedState {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("discard_saved_state", &other)),
        }
    }

    async fn reboot(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::Reboot {
                    backend_ref: backend_ref.to_owned(),
                },
                START_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("reboot", &other)),
        }
    }

    async fn delete(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::Delete {
                    backend_ref: backend_ref.to_owned(),
                },
                Duration::from_secs(120),
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("delete", &other)),
        }
    }

    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>> {
        match self
            .session
            .call(
                NodeRpcOp::Snapshots {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Snapshots(list) => Ok(list),
            other => Err(self.unexpected_reply("snapshots", &other)),
        }
    }

    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::Snapshot {
                    backend_ref: backend_ref.to_owned(),
                    name: name.to_owned(),
                    description: description.to_owned(),
                },
                Duration::from_secs(120),
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("snapshot", &other)),
        }
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::Revert {
                    backend_ref: backend_ref.to_owned(),
                    name: name.to_owned(),
                },
                Duration::from_secs(120),
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("revert", &other)),
        }
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::DeleteSnapshot {
                    backend_ref: backend_ref.to_owned(),
                    name: name.to_owned(),
                },
                Duration::from_secs(60),
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("delete_snapshot", &other)),
        }
    }

    /// Return purely logical console endpoints without eagerly binding any [`TcpBridge`] port.
    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>> {
        match self
            .session
            .call(
                NodeRpcOp::Consoles {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Consoles(endpoints) => Ok(endpoints),
            other => Err(self.unexpected_reply("consoles", &other)),
        }
    }

    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>> {
        match self
            .session
            .call(
                NodeRpcOp::IpAddress {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::OptString(ip) => Ok(ip),
            other => Err(self.unexpected_reply("ip_address", &other)),
        }
    }

    async fn guest_ping(&self, backend_ref: &str) -> LabResult<bool> {
        match self
            .session
            .call(
                NodeRpcOp::GuestPing {
                    backend_ref: backend_ref.to_owned(),
                },
                Duration::from_secs(15),
            )
            .await?
        {
            NodeRpcResult::Bool(ok) => Ok(ok),
            other => Err(self.unexpected_reply("guest_ping", &other)),
        }
    }

    async fn sync_time(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::SyncTime {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("sync_time", &other)),
        }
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
        match self
            .session
            .call(
                NodeRpcOp::Exec {
                    backend_ref: backend_ref.to_owned(),
                    program: program.to_owned(),
                    args: args.to_vec(),
                    timeout_secs,
                },
                rpc_timeout,
            )
            .await?
        {
            NodeRpcResult::Exec(out) => Ok(out),
            other => Err(self.unexpected_reply("exec", &other)),
        }
    }

    async fn push_file(&self, backend_ref: &str, local: &Path, guest_path: &str) -> LabResult<u64> {
        let meta = tokio::fs::metadata(local).await.map_err(|e| {
            LabError::backend(
                format!("Couldn't open local file {}: {e}", local.display()),
                None,
            )
        })?;
        let size_bytes = meta.len();
        let mut file = tokio::fs::File::open(local).await.map_err(|e| {
            LabError::backend(
                format!("Couldn't read local file {}: {e}", local.display()),
                None,
            )
        })?;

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
                .close(Some(crate::protocol::RpcError::timeout(
                    "File push timed out",
                    None,
                )))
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
                            stream
                                .close(Some(crate::protocol::RpcError::invalid(
                                    format!(
                                        "Screenshot stream exceeded the {DEFAULT_MAX_SCREENSHOT_BYTES} byte limit"
                                    ),
                                    None,
                                )))
                                .await;
                            return Err(LabError::invalid(
                                format!(
                                    "Screenshot exceeded the {DEFAULT_MAX_SCREENSHOT_BYTES} byte stream limit"
                                ),
                                None,
                            ));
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
        match self
            .session
            .call(
                NodeRpcOp::SendKey {
                    backend_ref: backend_ref.to_owned(),
                    keycodes: keycodes.to_vec(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("send_key", &other)),
        }
    }

    async fn send_mouse(&self, backend_ref: &str, events: &[MouseInputEvent]) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::SendMouse {
                    backend_ref: backend_ref.to_owned(),
                    events: events.to_vec(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("send_mouse", &other)),
        }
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
        match self
            .session
            .call(
                NodeRpcOp::SendKeySequence {
                    backend_ref: backend_ref.to_owned(),
                    steps: steps.to_vec(),
                    default_delay_ms,
                },
                timeout,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("send_key_sequence", &other)),
        }
    }

    async fn send_mouse_sequence(&self, backend_ref: &str, steps: &[MouseStep]) -> LabResult<()> {
        let est_ms: u64 = steps
            .iter()
            .map(|s| u64::from(s.dwell_ms.unwrap_or(0)))
            .fold(0u64, u64::saturating_add);
        let timeout = QUICK_RPC_TIMEOUT.max(Duration::from_millis(est_ms.saturating_add(30_000)));
        match self
            .session
            .call(
                NodeRpcOp::SendMouseSequence {
                    backend_ref: backend_ref.to_owned(),
                    steps: steps.to_vec(),
                },
                timeout,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("send_mouse_sequence", &other)),
        }
    }

    async fn display_geometry(&self, backend_ref: &str) -> LabResult<DisplayGeometry> {
        match self
            .session
            .call(
                NodeRpcOp::DisplayGeometry {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::DisplayGeometry(geom) => Ok(geom),
            other => Err(self.unexpected_reply("display_geometry", &other)),
        }
    }

    async fn release_all_inputs(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::ReleaseAllInputs {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("release_all_inputs", &other)),
        }
    }

    async fn execute_guest_act(
        &self,
        backend_ref: &str,
        req: &GuestActRequest,
    ) -> LabResult<GuestActResponse> {
        match self
            .session
            .call(
                NodeRpcOp::ExecuteGuestAct {
                    backend_ref: backend_ref.to_owned(),
                    req: req.clone(),
                },
                GUEST_ACT_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::GuestAct(resp) => Ok(resp),
            other => Err(self.unexpected_reply("execute_guest_act", &other)),
        }
    }

    async fn export_size(&self, backend_ref: &str) -> LabResult<u64> {
        match self
            .session
            .call(
                NodeRpcOp::ExportSize {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::U64(bytes) => Ok(bytes),
            other => Err(self.unexpected_reply("export_size", &other)),
        }
    }

    async fn remove_exported(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::RemoveExported {
                    backend_ref: backend_ref.to_owned(),
                },
                Duration::from_secs(120),
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("remove_exported", &other)),
        }
    }

    async fn discard_export(&self, export: &MachineExport) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::DiscardExport {
                    export: export.clone(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("discard_export", &other)),
        }
    }

    async fn nic(&self, backend_ref: &str) -> LabResult<NicInfo> {
        match self
            .session
            .call(
                NodeRpcOp::Nic {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Nic(info) => Ok(info),
            other => Err(self.unexpected_reply("nic", &other)),
        }
    }

    async fn apply_network(&self, backend_ref: &str, plan: &NetworkPlan) -> LabResult<NicInfo> {
        match self
            .session
            .call(
                NodeRpcOp::ApplyNetwork {
                    backend_ref: backend_ref.to_owned(),
                    plan: plan.clone(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Nic(info) => Ok(info),
            other => Err(self.unexpected_reply("apply_network", &other)),
        }
    }

    async fn claim(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::Claim {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("claim", &other)),
        }
    }

    async fn domain_stats(&self) -> LabResult<HashMap<String, DomainSample>> {
        match self
            .session
            .call(NodeRpcOp::DomainStats, QUICK_RPC_TIMEOUT)
            .await?
        {
            NodeRpcResult::DomainStats(stats) => Ok(stats),
            other => Err(self.unexpected_reply("domain_stats", &other)),
        }
    }

    async fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()> {
        match self
            .session
            .call(
                NodeRpcOp::Resize {
                    backend_ref: backend_ref.to_owned(),
                    resources: resources.clone(),
                },
                Duration::from_secs(60),
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(self.unexpected_reply("resize", &other)),
        }
    }

    async fn clone_machine(&self, spec: &CloneSpec, progress: ProgressFn<'_>) -> LabResult<String> {
        let opts = RpcOptions {
            on_progress: Some(progress),
            on_log: None,
            cancel: None,
        };
        match self
            .session
            .call_with_options(
                NodeRpcOp::Clone { spec: spec.clone() },
                CLONE_RPC_TIMEOUT,
                opts,
            )
            .await?
        {
            NodeRpcResult::String(name) => Ok(name),
            other => Err(self.unexpected_reply("clone_machine", &other)),
        }
    }
}
