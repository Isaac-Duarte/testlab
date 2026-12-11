//! [`lab_core::Provider`] implementation backed by a remote Mac node via [`crate::NodeHub`].

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    CloneSpec, ConsoleEndpoint, ConsoleProtocol, ConsoleScope, CreateSpec, DiscoveredMachine,
    ExecOutput, LabError, LabResult, MachineState, ProgressFn, Provider, ProviderKind, Resources,
    Snapshot,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::bridge::VncBridge;
use crate::hub::{NodeHub, StreamEvent};
use crate::protocol::{
    DEFAULT_MAX_PULL_FILE_BYTES, MAX_STREAM_CHUNK_BYTES, NodeRpcOp, NodeRpcResult, StreamTarget,
    VNC_BRIDGE_ACCEPT_TIMEOUT,
};

const QUICK_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Cloning from an uncached OCI image can pull several GiB on first use.
const CREATE_RPC_TIMEOUT: Duration = Duration::from_mins(30);
/// Local APFS clonefile + optional `tart set`.
const CLONE_RPC_TIMEOUT: Duration = Duration::from_secs(180);
const START_RPC_TIMEOUT: Duration = Duration::from_secs(90);
/// Writing guest RAM to `state.vzvmsave` and waiting for `tart run` to exit cleanly.
const HIBERNATE_RPC_TIMEOUT: Duration = Duration::from_secs(180);
const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(60);
const FILE_STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const FILE_TRANSFER_TIMEOUT: Duration = Duration::from_mins(15);

/// [`Provider`] driving a remote Apple Silicon Mac running Cirrus Labs Tart over [`NodeHub`].
#[derive(Clone)]
pub struct TartProvider {
    hub: Arc<NodeHub>,
    stop_timeout_secs: u64,
    vnc_accept_timeout: Duration,
}

impl TartProvider {
    /// Construct a new [`TartProvider`] backed by `hub`.
    pub fn new(hub: Arc<NodeHub>, stop_timeout_secs: u64) -> Self {
        Self {
            hub,
            stop_timeout_secs: stop_timeout_secs.max(5),
            vnc_accept_timeout: VNC_BRIDGE_ACCEPT_TIMEOUT,
        }
    }

    /// Override the loopback VNC bridge accept timeout (useful in deterministic tests).
    #[must_use]
    pub const fn with_vnc_accept_timeout(mut self, timeout: Duration) -> Self {
        self.vnc_accept_timeout = timeout;
        self
    }

    /// Access the underlying [`NodeHub`] (for node status / capacity inspection).
    pub const fn hub(&self) -> &Arc<NodeHub> {
        &self.hub
    }
}

fn unexpected_reply(op: &str, got: &NodeRpcResult) -> LabError {
    LabError::backend(
        format!("Unexpected reply from Mac node for {op}: {got:?}"),
        None,
    )
}

#[async_trait]
impl Provider for TartProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Tart
    }

    async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
        match self.hub.call(NodeRpcOp::List, QUICK_RPC_TIMEOUT).await? {
            NodeRpcResult::Machines(ms) => Ok(ms),
            other => Err(unexpected_reply("list", &other)),
        }
    }

    async fn state(&self, backend_ref: &str) -> LabResult<MachineState> {
        match self
            .hub
            .call(
                NodeRpcOp::State {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::MachineState(s) => Ok(s),
            other => Err(unexpected_reply("state", &other)),
        }
    }

    async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
        match self
            .hub
            .call(NodeRpcOp::Create { spec: spec.clone() }, CREATE_RPC_TIMEOUT)
            .await?
        {
            NodeRpcResult::String(name) => Ok(name),
            other => Err(unexpected_reply("create", &other)),
        }
    }

    async fn start(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .hub
            .call(
                NodeRpcOp::Start {
                    backend_ref: backend_ref.to_owned(),
                },
                START_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(unexpected_reply("start", &other)),
        }
    }

    async fn stop(&self, backend_ref: &str, force: bool) -> LabResult<()> {
        let timeout_secs = if force { 10 } else { self.stop_timeout_secs };
        let rpc_timeout = Duration::from_secs(timeout_secs.saturating_add(15));
        match self
            .hub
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
            other => Err(unexpected_reply("stop", &other)),
        }
    }

    async fn hibernate(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .hub
            .call(
                NodeRpcOp::Hibernate {
                    backend_ref: backend_ref.to_owned(),
                },
                HIBERNATE_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(unexpected_reply("hibernate", &other)),
        }
    }

    async fn discard_saved_state(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .hub
            .call(
                NodeRpcOp::DiscardSavedState {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(unexpected_reply("discard_saved_state", &other)),
        }
    }

    async fn reboot(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .hub
            .call(
                NodeRpcOp::Reboot {
                    backend_ref: backend_ref.to_owned(),
                },
                START_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(unexpected_reply("reboot", &other)),
        }
    }

    async fn delete(&self, backend_ref: &str) -> LabResult<()> {
        match self
            .hub
            .call(
                NodeRpcOp::Delete {
                    backend_ref: backend_ref.to_owned(),
                },
                Duration::from_secs(120),
            )
            .await?
        {
            NodeRpcResult::Unit => Ok(()),
            other => Err(unexpected_reply("delete", &other)),
        }
    }

    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>> {
        match self
            .hub
            .call(
                NodeRpcOp::Snapshots {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Snapshots(list) => Ok(list),
            other => Err(unexpected_reply("snapshots", &other)),
        }
    }

    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()> {
        match self
            .hub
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
            other => Err(unexpected_reply("snapshot", &other)),
        }
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        match self
            .hub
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
            other => Err(unexpected_reply("revert", &other)),
        }
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        match self
            .hub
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
            other => Err(unexpected_reply("delete_snapshot", &other)),
        }
    }

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>> {
        let info = match self
            .hub
            .call(
                NodeRpcOp::ConsoleInfo {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Console(c) => c,
            other => return Err(unexpected_reply("consoles", &other)),
        };

        if !info.available {
            return Ok(Vec::new());
        }

        let port = VncBridge::bind(
            self.hub.clone(),
            backend_ref.to_owned(),
            self.vnc_accept_timeout,
        )
        .await?;
        Ok(vec![ConsoleEndpoint {
            protocol: ConsoleProtocol::Vnc,
            scope: ConsoleScope::HostLoopback,
            host: "127.0.0.1".into(),
            port,
            password: info.password,
            username: None,
        }])
    }

    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>> {
        match self
            .hub
            .call(
                NodeRpcOp::IpAddress {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::OptString(ip) => Ok(ip),
            other => Err(unexpected_reply("ip_address", &other)),
        }
    }

    async fn guest_ping(&self, backend_ref: &str) -> LabResult<bool> {
        match self
            .hub
            .call(
                NodeRpcOp::GuestPing {
                    backend_ref: backend_ref.to_owned(),
                },
                Duration::from_secs(15),
            )
            .await?
        {
            NodeRpcResult::Bool(ok) => Ok(ok),
            other => Err(unexpected_reply("guest_ping", &other)),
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
            .hub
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
            other => Err(unexpected_reply("exec", &other)),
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
            .hub
            .open_stream(
                StreamTarget::PushFile {
                    backend_ref: backend_ref.to_owned(),
                    guest_path: guest_path.to_owned(),
                    size_bytes,
                },
                FILE_STREAM_OPEN_TIMEOUT,
            )
            .await?;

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

        let done = tokio::time::timeout(FILE_TRANSFER_TIMEOUT, async {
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
                "Mac node closed file push stream unexpectedly",
                None,
            ))
        })
        .await;

        match done {
            Ok(res) => res,
            Err(_) => Err(LabError::backend(
                "Timed out waiting for Mac node to copy file into guest",
                None,
            )),
        }
    }

    async fn pull_file(&self, backend_ref: &str, guest_path: &str, local: &Path) -> LabResult<u64> {
        let mut stream = self
            .hub
            .open_stream(
                StreamTarget::PullFile {
                    backend_ref: backend_ref.to_owned(),
                    guest_path: guest_path.to_owned(),
                    max_bytes: DEFAULT_MAX_PULL_FILE_BYTES,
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
                        file.write_all(&bytes).await.map_err(|e| {
                            LabError::backend(
                                format!("Error writing {}: {e}", local.display()),
                                None,
                            )
                        })?;
                        written += bytes.len() as u64;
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
                "Mac node closed file pull stream unexpectedly",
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
                    "Timed out pulling file from Mac guest",
                    None,
                ))
            }
        }
    }

    async fn screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>> {
        match self
            .hub
            .call(
                NodeRpcOp::Screenshot {
                    backend_ref: backend_ref.to_owned(),
                },
                QUICK_RPC_TIMEOUT,
            )
            .await?
        {
            NodeRpcResult::Bytes(png) => Ok(png),
            other => Err(unexpected_reply("screenshot", &other)),
        }
    }

    async fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()> {
        match self
            .hub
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
            other => Err(unexpected_reply("resize", &other)),
        }
    }

    async fn clone_machine(&self, spec: &CloneSpec, progress: ProgressFn<'_>) -> LabResult<String> {
        progress(0.1);
        let name = match self
            .hub
            .call(NodeRpcOp::Clone { spec: spec.clone() }, CLONE_RPC_TIMEOUT)
            .await?
        {
            NodeRpcResult::String(name) => name,
            other => return Err(unexpected_reply("clone_machine", &other)),
        };
        progress(1.0);
        Ok(name)
    }
}
