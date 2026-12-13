//! End-to-end loopback WebSocket and in-memory transport integration tests for `lab-node`
//! Protocol v2: handshake & identity validation, full `RemoteProvider` parity, lazy SSRF-safe
//! `TcpBridge` console relay, credit-controlled `PushFile`/`PullFile { max_bytes }`, per-stream
//! credit isolation, priority control lane, `RpcProgress`/`RpcLog`/`RpcCancel`, decoupled
//! `sample_capacity()`, bidirectional liveness watchdogs, atomic session replacement, and
//! `--ca-cert` PEM loading via `rustls-pki-types`.

#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use lab_core::{
    ArchiveProvider, CloneSpec, ConsoleEndpoint, ConsoleProtocol, ConsoleScope, CreateSpec,
    CuaProvider, DiscoveredMachine, DomainSample, ExecOutput, GuestProvider, LabError, LabResult,
    MachineExport, MachineOpsProvider, MachineState, MouseButton, MouseInputEvent, NetworkPlan,
    NetworkProvider, NicInfo, NodeCapacity, NodeStatus, OsFamily, Ownership, ProgressFn, Provider,
    ProviderKind, Resources, Snapshot, SnapshotProvider,
};
use lab_node::{
    DEFAULT_ARTIFACT_CHUNK_BYTES, ImageRef, NodeCapabilities, NodeMessage, NodeSession,
    NodeSessionConfig, PROTOCOL_VERSION, RemoteProvider, RpcError, RpcOptions, StreamTarget,
    WsFrame,
};
use lab_node_proto::{
    ConsoleDialer, NodeHooks, NodeMetricsProbe, ProviderConsoleDialer, RpcContext, WelcomeInfo,
};
use lab_node_worker::client::adapt_tungstenite;
use lab_node_worker::{
    NodeClient, NodeClientConfig, build_ws_tls_config, load_root_certs_from_pem,
};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

/// Self-signed Ed25519 test CA certificate (generated solely for unit-testing PEM loading).
const TEST_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBSDCB+6ADAgECAhRBIGlMCOz7w/GAdbS+o3qv83q0EDAFBgMrZXAwGjEYMBYG
A1UEAwwPdGVzdGxhYi10ZXN0LWNhMB4XDTI2MTIxMTE3NTE1NFoXDTM2MTIwODE3
NTE1NFowGjEYMBYGA1UEAwwPdGVzdGxhYi10ZXN0LWNhMCowBQYDK2VwAyEAiU86
4EqQZXqswA8kLACAlkDAE321Z/YG8WhAq3wCcYOjUzBRMB0GA1UdDgQWBBQVCBOD
WqqA9y1wjVBLK/yRAuTdJDAfBgNVHSMEGDAWgBQVCBODWqqA9y1wjVBLK/yRAuTd
JDAPBgNVHRMBAf8EBTADAQH/MAUGAytlcANBADNRXWDBCLG5vAsujMZ2g2lLJQWf
ja79D5nZiHOYmARAr45HvzMyKfX4JTsgmwa8pDorqPV/LyVWeLuZAj9cGQY=
-----END CERTIFICATE-----
";

// ---------------------------------------------------------------------------
// Test fakes & helpers
// ---------------------------------------------------------------------------

struct MemWs {
    tx: mpsc::Sender<WsFrame>,
    rx: mpsc::Receiver<WsFrame>,
}

impl Stream for MemWs {
    type Item = Result<WsFrame, String>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx).map(|opt| opt.map(Ok))
    }
}

impl Sink<WsFrame> for MemWs {
    type Error = String;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: WsFrame) -> Result<(), Self::Error> {
        self.tx
            .try_send(item)
            .map_err(|e| format!("mem ws send failed: {e}"))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

fn ws_pair() -> (MemWs, MemWs) {
    let (a_tx, b_rx) = mpsc::channel(256);
    let (b_tx, a_rx) = mpsc::channel(256);
    (MemWs { tx: a_tx, rx: a_rx }, MemWs { tx: b_tx, rx: b_rx })
}

struct BackpressureWs {
    tx: tokio_util::sync::PollSender<WsFrame>,
    rx: mpsc::Receiver<WsFrame>,
}

impl Stream for BackpressureWs {
    type Item = Result<WsFrame, String>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx).map(|opt| opt.map(Ok))
    }
}

impl Sink<WsFrame> for BackpressureWs {
    type Error = String;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.tx
            .poll_reserve(cx)
            .map_err(|_| "backpressure ws closed".to_owned())
    }

    fn start_send(mut self: Pin<&mut Self>, item: WsFrame) -> Result<(), Self::Error> {
        self.tx
            .send_item(item)
            .map_err(|_| "backpressure ws closed".to_owned())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

struct MockMetrics {
    capabilities: NodeCapabilities,
    reserve_mib: u64,
}

impl MockMetrics {
    fn kvm() -> Self {
        Self {
            capabilities: NodeCapabilities {
                live_snapshots: true,
                hibernate: true,
                send_key: true,
                send_mouse: true,
                net_offline: true,
                net_isolated: true,
                net_slow_tc: true,
                flatten_disk: true,
                archive_export: true,
                domain_stats: true,
                cdrom_media: true,
                remote_update: true,
            },
            reserve_mib: 2048,
        }
    }
}

#[async_trait]
impl NodeMetricsProbe for MockMetrics {
    async fn sample_capacity(&self, effective_max_vms: Option<u32>) -> NodeCapacity {
        NodeCapacity {
            hostname: "kvm-test.local".into(),
            memory_total_mib: 65_536,
            memory_available_mib: 48_000,
            memory_reserved_mib: self.reserve_mib,
            disk_total_gib: 1000,
            disk_free_gib: 700,
            cpu_threads: 16,
            max_vms: effective_max_vms.unwrap_or(0),
            running_vms: 1,
            cached_images: vec!["sha256-base-a".into()],
            ..NodeCapacity::default()
        }
    }

    async fn probe_capabilities(&self) -> NodeCapabilities {
        self.capabilities.clone()
    }
}

#[derive(Clone)]
struct FakeVm {
    state: MachineState,
    resources: Resources,
    vnc_addr: Option<SocketAddr>,
    snapshots: HashMap<String, Snapshot>,
    guest_files: HashMap<String, Vec<u8>>,
    claimed: bool,
    last_keys: Vec<u32>,
    last_mouse: Vec<MouseInputEvent>,
    last_network: NetworkPlan,
    screenshot_bytes: Vec<u8>,
}

struct FakeProvider {
    kind: ProviderKind,
    vms: Mutex<HashMap<String, FakeVm>>,
    pause_exec: AtomicBool,
    block_exec: Arc<Notify>,
}

impl FakeProvider {
    fn new(kind: ProviderKind) -> Self {
        let mut vms = HashMap::new();
        vms.insert(
            "tl-vm-1".into(),
            FakeVm {
                state: MachineState::Stopped,
                resources: Resources {
                    vcpus: 4,
                    memory_mib: 8192,
                    disk_gib: 64,
                },
                vnc_addr: None,
                snapshots: HashMap::new(),
                guest_files: HashMap::new(),
                claimed: false,
                last_keys: Vec::new(),
                last_mouse: Vec::new(),
                last_network: NetworkPlan::normal(),
                screenshot_bytes: vec![0x89, b'P', b'N', b'G'],
            },
        );
        Self {
            kind,
            vms: Mutex::new(vms),
            pause_exec: AtomicBool::new(false),
            block_exec: Arc::new(Notify::new()),
        }
    }
}

async fn spawn_echo_console_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                if tcp.write_all(b"RFB 003.008\n").await.is_err() {
                    return;
                }
                let mut buf = [0u8; 4096];
                while let Ok(n) = tcp.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if tcp.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    addr
}

#[async_trait]
impl Provider for FakeProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
        let map = self.vms.lock().unwrap();
        Ok(map
            .iter()
            .map(|(name, vm)| DiscoveredMachine {
                backend_ref: name.clone(),
                state: vm.state,
                resources: vm.resources.clone(),
                os_hint: Some(OsFamily::Linux),
                managed: true,
                ownership: Ownership::Ours,
                disk_used_bytes: Some(1024 * 1024),
            })
            .collect())
    }

    async fn state(&self, backend_ref: &str) -> LabResult<MachineState> {
        self.vms
            .lock()
            .unwrap()
            .get(backend_ref)
            .map(|v| v.state)
            .ok_or_else(|| LabError::not_found(backend_ref))
    }

    async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
        self.vms.lock().unwrap().insert(
            spec.backend_name.clone(),
            FakeVm {
                state: MachineState::Stopped,
                resources: spec.resources.clone(),
                vnc_addr: None,
                snapshots: HashMap::new(),
                guest_files: HashMap::new(),
                claimed: true,
                last_keys: Vec::new(),
                last_mouse: Vec::new(),
                last_network: NetworkPlan::normal(),
                screenshot_bytes: vec![0x89, b'P', b'N', b'G'],
            },
        );
        Ok(spec.backend_name.clone())
    }

    async fn start(&self, backend_ref: &str) -> LabResult<()> {
        let addr = spawn_echo_console_server().await;
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        vm.state = MachineState::Running;
        vm.vnc_addr = Some(addr);
        Ok(())
    }

    async fn stop(&self, backend_ref: &str, _force: bool) -> LabResult<()> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        vm.state = MachineState::Stopped;
        vm.vnc_addr = None;
        Ok(())
    }

    async fn reboot(&self, backend_ref: &str) -> LabResult<()> {
        if !self.vms.lock().unwrap().contains_key(backend_ref) {
            return Err(LabError::not_found(backend_ref));
        }
        Ok(())
    }

    async fn delete(&self, backend_ref: &str) -> LabResult<()> {
        self.vms
            .lock()
            .unwrap()
            .remove(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        Ok(())
    }

    async fn consoles(&self, backend_ref: &str) -> LabResult<Vec<ConsoleEndpoint>> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        let Some(addr) = vm.vnc_addr else {
            return Ok(Vec::new());
        };
        Ok(vec![ConsoleEndpoint {
            protocol: ConsoleProtocol::Vnc,
            scope: ConsoleScope::HostLoopback,
            host: addr.ip().to_string(),
            port: addr.port(),
            password: Some("ephemeral-pw".into()),
            username: None,
        }])
    }

    async fn ip_address(&self, backend_ref: &str) -> LabResult<Option<String>> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        Ok((vm.state == MachineState::Running).then(|| "192.168.122.42".into()))
    }

    async fn claim(&self, backend_ref: &str) -> LabResult<()> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        vm.claimed = true;
        Ok(())
    }

    async fn domain_stats(&self) -> LabResult<HashMap<String, DomainSample>> {
        let mut stats = HashMap::new();
        stats.insert(
            "tl-vm-1".into(),
            DomainSample {
                cpu_time_ns: 999_000,
                vcpus: 4,
                memory_used_mib: Some(2048),
                memory_total_mib: 8192,
                disk_used_bytes: None,
            },
        );
        Ok(stats)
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
}

#[async_trait]
impl SnapshotProvider for FakeProvider {
    async fn snapshots(&self, backend_ref: &str) -> LabResult<Vec<Snapshot>> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        Ok(vm.snapshots.values().cloned().collect())
    }

    async fn snapshot(&self, backend_ref: &str, name: &str, description: &str) -> LabResult<()> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        vm.snapshots.insert(
            name.to_owned(),
            Snapshot {
                name: name.to_owned(),
                description: description.to_owned(),
                created_at: OffsetDateTime::now_utc(),
                is_current: true,
                created_by: None,
                size_bytes: Some(4096),
                packs_snapshot: Vec::new(),
                clean_packs: Vec::new(),
            },
        );
        Ok(())
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        if !vm.snapshots.contains_key(name) {
            return Err(LabError::not_found(name));
        }
        Ok(())
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> LabResult<()> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        vm.snapshots.remove(name);
        Ok(())
    }
}

#[async_trait]
impl MachineOpsProvider for FakeProvider {
    async fn hibernate(&self, backend_ref: &str) -> LabResult<()> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        vm.state = MachineState::Hibernated;
        vm.vnc_addr = None;
        Ok(())
    }

    async fn resize(&self, backend_ref: &str, resources: &Resources) -> LabResult<()> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        vm.resources = resources.clone();
        Ok(())
    }

    async fn clone_machine(&self, spec: &CloneSpec, progress: ProgressFn<'_>) -> LabResult<String> {
        progress(0.25);
        progress(0.75);
        let mut map = self.vms.lock().unwrap();
        let src = map
            .get(&spec.source_backend_ref)
            .cloned()
            .ok_or_else(|| LabError::not_found(&spec.source_backend_ref))?;
        map.insert(spec.target_backend_name.clone(), src);
        progress(1.0);
        Ok(spec.target_backend_name.clone())
    }
}

#[async_trait]
impl GuestProvider for FakeProvider {
    async fn guest_ping(&self, backend_ref: &str) -> LabResult<bool> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        Ok(vm.state == MachineState::Running)
    }

    async fn sync_time(&self, backend_ref: &str) -> LabResult<()> {
        if !self.vms.lock().unwrap().contains_key(backend_ref) {
            return Err(LabError::not_found(backend_ref));
        }
        Ok(())
    }

    async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        _timeout: Option<Duration>,
    ) -> LabResult<ExecOutput> {
        if self.pause_exec.load(Ordering::SeqCst) {
            self.block_exec.notified().await;
        }
        if !self.vms.lock().unwrap().contains_key(backend_ref) {
            return Err(LabError::not_found(backend_ref));
        }
        Ok(ExecOutput {
            exit_code: 0,
            stdout: format!("{program} {}", args.join(" ")),
            stderr: String::new(),
        })
    }

    async fn push_file(&self, backend_ref: &str, local: &Path, guest_path: &str) -> LabResult<u64> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let meta = tokio::fs::metadata(local).await.unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
        let bytes = tokio::fs::read(local)
            .await
            .map_err(|e| LabError::backend(format!("read staged: {e}"), None))?;
        let len = bytes.len() as u64;
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        vm.guest_files.insert(guest_path.to_owned(), bytes);
        Ok(len)
    }

    async fn pull_file(&self, backend_ref: &str, guest_path: &str, local: &Path) -> LabResult<u64> {
        let bytes = {
            let map = self.vms.lock().unwrap();
            let vm = map
                .get(backend_ref)
                .ok_or_else(|| LabError::not_found(backend_ref))?;
            vm.guest_files
                .get(guest_path)
                .cloned()
                .ok_or_else(|| LabError::not_found(guest_path))?
        };
        tokio::fs::write(local, &bytes)
            .await
            .map_err(|e| LabError::backend(format!("write staged: {e}"), None))?;
        Ok(bytes.len() as u64)
    }
}

#[async_trait]
impl CuaProvider for FakeProvider {
    async fn screenshot(&self, backend_ref: &str) -> LabResult<Vec<u8>> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        Ok(vm.screenshot_bytes.clone())
    }

    async fn send_key(&self, backend_ref: &str, keycodes: &[u32]) -> LabResult<()> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        vm.last_keys = keycodes.to_vec();
        Ok(())
    }

    async fn send_mouse_sequence(
        &self,
        backend_ref: &str,
        steps: &[lab_core::MouseStep],
    ) -> LabResult<()> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        for step in steps {
            if !step.events.is_empty() {
                vm.last_mouse.clone_from(&step.events);
            }
        }
        Ok(())
    }
}

#[async_trait]
impl ArchiveProvider for FakeProvider {
    async fn export_size(&self, backend_ref: &str) -> LabResult<u64> {
        if !self.vms.lock().unwrap().contains_key(backend_ref) {
            return Err(LabError::not_found(backend_ref));
        }
        Ok(123_456)
    }

    async fn remove_exported(&self, backend_ref: &str) -> LabResult<()> {
        self.delete(backend_ref).await
    }

    async fn discard_export(&self, _export: &MachineExport) -> LabResult<()> {
        Ok(())
    }
}

#[async_trait]
impl NetworkProvider for FakeProvider {
    async fn nic(&self, backend_ref: &str) -> LabResult<NicInfo> {
        if !self.vms.lock().unwrap().contains_key(backend_ref) {
            return Err(LabError::not_found(backend_ref));
        }
        Ok(NicInfo {
            mac: Some("52:54:00:11:22:33".into()),
            tap: Some("vnet0".into()),
        })
    }

    async fn apply_network(&self, backend_ref: &str, plan: &NetworkPlan) -> LabResult<NicInfo> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| LabError::not_found(backend_ref))?;
        vm.last_network = plan.clone();
        Ok(NicInfo {
            mac: Some("52:54:00:11:22:33".into()),
            tap: Some("vnet0".into()),
        })
    }
}

struct RecordingHooks {
    welcome: Mutex<Option<WelcomeInfo>>,
    block_ensure: AtomicBool,
    ensure_started: Arc<Notify>,
    ensure_cancelled: Arc<AtomicBool>,
}

impl RecordingHooks {
    fn new() -> Self {
        Self {
            welcome: Mutex::new(None),
            block_ensure: AtomicBool::new(false),
            ensure_started: Arc::new(Notify::new()),
            ensure_cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl NodeHooks for RecordingHooks {
    async fn on_welcome(&self, welcome: &WelcomeInfo) -> Result<(), RpcError> {
        *self.welcome.lock().unwrap() = Some(welcome.clone());
        Ok(())
    }

    async fn ensure_image(&self, _image: &ImageRef, ctx: &RpcContext) -> Result<(), RpcError> {
        ctx.log("starting image pull").await;
        ctx.progress(0.25).await;
        if self.block_ensure.load(Ordering::SeqCst) {
            self.ensure_started.notify_waiters();
            ctx.cancel_token().cancelled().await;
            self.ensure_cancelled.store(true, Ordering::SeqCst);
            return Err(RpcError::cancelled("ensure_image cancelled"));
        }
        ctx.log("verifying sha256").await;
        ctx.progress(0.85).await;
        Ok(())
    }
}

/// Spawn a real loopback TCP WebSocket server hosting `session` + real `NodeClient::run_forever`.
async fn spawn_loopback_ws_pair(
    session_cfg: NodeSessionConfig,
    credit_window: u32,
) -> (
    Arc<NodeSession>,
    RemoteProvider,
    Arc<FakeProvider>,
    Arc<RecordingHooks>,
    CancellationToken,
    tempfile::TempDir,
) {
    let session = Arc::new(NodeSession::new(session_cfg));
    let provider_remote = RemoteProvider::new(session.clone(), ProviderKind::Libvirt, 30);
    let fake_provider = Arc::new(FakeProvider::new(ProviderKind::Libvirt));
    let hooks = Arc::new(RecordingHooks::new());
    let staging = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_session = session.clone();
    let srv_shutdown = shutdown.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let s = srv_session.clone();
            let cancel = srv_shutdown.clone();
            tokio::spawn(async move {
                let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let _ = s.accept_session(adapt_tungstenite(ws), cancel).await;
            });
        }
    });

    let mut client_cfg = NodeClientConfig::new(
        format!("ws://{addr}/api/node/ws"),
        session.node_id(),
        "KVM Test Worker",
        "labnode_deadbeef_secret",
        vec![OsFamily::Linux, OsFamily::Windows],
    );
    client_cfg.staging_dir = staging.path().to_path_buf();
    client_cfg.stream_credit_window = credit_window;

    let provider_dyn: Arc<dyn Provider> = fake_provider.clone();
    let metrics: Arc<dyn NodeMetricsProbe> = Arc::new(MockMetrics::kvm());
    let dialer: Arc<dyn ConsoleDialer> = Arc::new(ProviderConsoleDialer::new(provider_dyn.clone()));
    let client =
        NodeClient::new(client_cfg, provider_dyn, metrics, dialer).with_hooks(hooks.clone());

    let cli_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let _ = client.run_forever(cli_shutdown).await;
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !session.is_online() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for loopback WS NodeSession to come online"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    (
        session,
        provider_remote,
        fake_provider,
        hooks,
        shutdown,
        staging,
    )
}

// ---------------------------------------------------------------------------
// Integration tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn handshake_validates_version_identity_provider_and_populates_welcome() {
    let cfg = NodeSessionConfig::new("kvm-1", "KVM Main", "labd-inst-001")
        .with_expected_provider(ProviderKind::Libvirt)
        .with_max_vms(None)
        .with_memory_reserve_mib(4096)
        .with_artifact_storage_origin(Some("https://acct.r2.cloudflarestorage.com".into()));

    let (session, _remote, _fake, hooks, shutdown, _tmp) =
        spawn_loopback_ws_pair(cfg, 64 * 1024).await;

    let snap = session.snapshot();
    assert_eq!(snap.status, NodeStatus::Online);
    assert_eq!(snap.provider, Some(ProviderKind::Libvirt));
    assert_eq!(snap.effective_max_vms, None);
    assert_eq!(snap.supported_os, vec![OsFamily::Linux, OsFamily::Windows]);
    assert!(snap.capabilities.net_slow_tc);
    assert!(snap.capabilities.live_snapshots);

    let welcome = hooks.welcome.lock().unwrap().clone().unwrap();
    assert_eq!(welcome.labd_instance_id, "labd-inst-001");
    assert_eq!(welcome.effective_max_vms, None);
    // max(server 4096, node 2048) == 4096
    assert_eq!(welcome.memory_reserve_mib, 4096);
    assert_eq!(welcome.artifact_chunk_bytes, DEFAULT_ARTIFACT_CHUNK_BYTES);
    assert_eq!(
        welcome.artifact_storage_origin.as_deref(),
        Some("https://acct.r2.cloudflarestorage.com")
    );

    shutdown.cancel();

    // Rejection checks: wrong protocol version, mismatched node_id, mismatched provider.
    let reject_session = NodeSession::new(
        NodeSessionConfig::new("kvm-expected", "KVM", "inst")
            .with_expected_provider(ProviderKind::Libvirt),
    );
    let base_cap = MockMetrics::kvm().sample_capacity(None).await;

    for (ver, nid, prov, expected_err) in [
        (1, "kvm-expected", ProviderKind::Libvirt, "protocol version"),
        (
            PROTOCOL_VERSION,
            "spoofed-node",
            ProviderKind::Libvirt,
            "node_id",
        ),
        (
            PROTOCOL_VERSION,
            "kvm-expected",
            ProviderKind::Tart,
            "provider",
        ),
    ] {
        let (srv_ws, mut cli_ws) = ws_pair();
        let hello = NodeMessage::Hello {
            protocol_version: ver,
            node_id: nid.into(),
            node_name: "Bad".into(),
            node_version: "0.1.0".into(),
            provider: prov,
            arch: "x86_64".into(),
            supported_os: vec![OsFamily::Linux],
            capabilities: NodeCapabilities::default(),
            capacity: base_cap.clone(),
            target_triple: None,
            boot_id: None,
            min_protocol_version: None,
            max_protocol_version: None,
            update_report: None,
        };
        cli_ws
            .send(WsFrame::Text(serde_json::to_string(&hello).unwrap()))
            .await
            .unwrap();
        let err = reject_session
            .accept_session(srv_ws, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            err.contains(expected_err),
            "expected error containing {expected_err:?}, got {err:?}"
        );
    }
}

#[tokio::test]
async fn remote_provider_full_parity_over_loopback_ws() {
    let cfg = NodeSessionConfig::new("kvm-parity", "KVM Parity", "inst-p")
        .with_expected_provider(ProviderKind::Libvirt);
    let (_session, remote, fake, _hooks, shutdown, _tmp) =
        spawn_loopback_ws_pair(cfg, 64 * 1024).await;

    assert_eq!(remote.kind(), ProviderKind::Libvirt);
    assert_eq!(remote.list().await.unwrap().len(), 1);

    // Create + start + state + ip + guest_ping + sync_time
    let created = remote
        .create(&CreateSpec {
            backend_name: "tl-vm-2".into(),
            os: OsFamily::Linux,
            os_variant: "ubuntu-24.04".into(),
            resources: Resources {
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 32,
            },
            base_image: Some("/var/lib/testlab/base.qcow2".into()),
            install_media: Vec::new(),
            network: "default".into(),
            hardware: lab_core::MachineHardwareConfig::default(),
        })
        .await
        .unwrap();
    assert_eq!(created, "tl-vm-2");

    remote.start("tl-vm-2").await.unwrap();
    assert_eq!(
        remote.state("tl-vm-2").await.unwrap(),
        MachineState::Running
    );
    assert_eq!(
        remote.ip_address("tl-vm-2").await.unwrap().as_deref(),
        Some("192.168.122.42")
    );
    assert!(remote.guest_ping("tl-vm-2").await.unwrap());
    remote.sync_time("tl-vm-2").await.unwrap();

    // Exec, screenshot, send_key, send_mouse
    let exec = remote
        .exec(
            "tl-vm-2",
            "echo",
            &["hello".into()],
            Some(Duration::from_secs(5)),
        )
        .await
        .unwrap();
    assert_eq!(exec.exit_code, 0);
    assert_eq!(exec.stdout, "echo hello");
    assert_eq!(
        remote.screenshot("tl-vm-2").await.unwrap(),
        vec![0x89, b'P', b'N', b'G']
    );

    remote.send_key("tl-vm-2", &[28, 57]).await.unwrap();
    remote
        .send_mouse_sequence(
            "tl-vm-2",
            &[lab_core::MouseStep::new(
                vec![
                    MouseInputEvent::AbsMove { x: 1000, y: 2000 },
                    MouseInputEvent::Button {
                        button: MouseButton::Left,
                        down: true,
                    },
                ],
                None,
            )],
        )
        .await
        .unwrap();
    {
        let map = fake.vms.lock().unwrap();
        let vm = map.get("tl-vm-2").unwrap();
        assert_eq!(vm.last_keys, vec![28, 57]);
        assert_eq!(vm.last_mouse.len(), 2);
    }

    // Snapshots
    remote
        .snapshot("tl-vm-2", "clean", "initial")
        .await
        .unwrap();
    assert_eq!(remote.snapshots("tl-vm-2").await.unwrap().len(), 1);
    remote.revert("tl-vm-2", "clean").await.unwrap();
    remote.delete_snapshot("tl-vm-2", "clean").await.unwrap();
    assert!(remote.snapshots("tl-vm-2").await.unwrap().is_empty());

    // Networking + claim + domain_stats
    let nic = remote.nic("tl-vm-2").await.unwrap();
    assert_eq!(nic.mac.as_deref(), Some("52:54:00:11:22:33"));
    let offline_plan = NetworkPlan {
        link_up: false,
        isolate_peers: None,
        shaping: None,
    };
    remote
        .apply_network("tl-vm-2", &offline_plan)
        .await
        .unwrap();
    remote.claim("tl-vm-2").await.unwrap();
    let stats = remote.domain_stats().await.unwrap();
    assert_eq!(stats["tl-vm-1"].cpu_time_ns, 999_000);

    // Clone with streaming RpcProgress forwarded to ProgressFn!
    let progress_events = Arc::new(Mutex::new(Vec::<f32>::new()));
    let pe = progress_events.clone();
    let cloned = remote
        .clone_machine(
            &CloneSpec {
                source_backend_ref: "tl-vm-2".into(),
                target_backend_name: "tl-vm-3".into(),
                snapshot: None,
                resources: None,
                network: None,
            },
            &move |p| pe.lock().unwrap().push(p),
        )
        .await
        .unwrap();
    assert_eq!(cloned, "tl-vm-3");
    assert!(
        progress_events.lock().unwrap().len() >= 2,
        "expected streamed RpcProgress events during clone_machine"
    );

    // Hibernate, force stop (discards saved state), resize, reboot, export ops, stop, delete
    remote.hibernate("tl-vm-2").await.unwrap();
    assert_eq!(
        remote.state("tl-vm-2").await.unwrap(),
        MachineState::Hibernated
    );
    remote.stop("tl-vm-2", true).await.unwrap();
    assert_eq!(
        remote.state("tl-vm-2").await.unwrap(),
        MachineState::Stopped
    );
    remote
        .resize(
            "tl-vm-2",
            &Resources {
                vcpus: 8,
                memory_mib: 16_384,
                disk_gib: 100,
            },
        )
        .await
        .unwrap();
    remote.reboot("tl-vm-2").await.unwrap();
    assert_eq!(remote.export_size("tl-vm-2").await.unwrap(), 123_456);
    remote.remove_exported("tl-vm-2").await.unwrap();
    remote
        .discard_export(&MachineExport {
            backend_ref: "tl-vm-2".into(),
            definition: String::new(),
            files: Vec::new(),
            size_bytes: 0,
            base_image: None,
        })
        .await
        .unwrap();
    remote.stop("tl-vm-3", true).await.unwrap();
    remote.delete("tl-vm-3").await.unwrap();

    shutdown.cancel();
}

#[tokio::test]
async fn lazy_tcp_bridge_and_ssrf_safe_console_stream() {
    let cfg = NodeSessionConfig::new("kvm-console", "KVM Console", "inst-c");
    let (_session, remote, _fake, _hooks, shutdown, _tmp) =
        spawn_loopback_ws_pair(cfg, 64 * 1024).await;

    remote.start("tl-vm-1").await.unwrap();

    // consoles() returns logical endpoints without binding any TcpBridge listener yet.
    let endpoints = remote.consoles("tl-vm-1").await.unwrap();
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].protocol, ConsoleProtocol::Vnc);

    // Bind lazy single-use loopback TcpBridge for the chosen protocol.
    let port = remote
        .bind_console_bridge("tl-vm-1", ConsoleProtocol::Vnc, Duration::from_secs(5))
        .await
        .unwrap();

    // Connect first client (simulating guacd) and verify bidirectional RFB relay.
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut banner = [0u8; 12];
    tcp.read_exact(&mut banner).await.unwrap();
    assert_eq!(&banner, b"RFB 003.008\n");

    tcp.write_all(b"client-rfb-hello").await.unwrap();
    let mut echo = [0u8; 16];
    tcp.read_exact(&mut echo).await.unwrap();
    assert_eq!(&echo, b"client-rfb-hello");

    // Second TCP connection to the same ephemeral port MUST be refused (single-use listener).
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "TcpBridge listener must be dropped after first accept"
    );

    drop(tcp);
    shutdown.cancel();
}

#[tokio::test]
async fn push_and_pull_file_exercise_credits_and_enforce_max_bytes() {
    // Deliberately tiny 4 KiB credit window transferring a 64 KiB file (16x window)
    // to prove StreamCredit replenishment works end-to-end in both directions!
    let credit_window = 4096;
    let cfg = NodeSessionConfig::new("kvm-xfer", "KVM Xfer", "inst-x")
        .with_stream_credit_window(credit_window);
    let (_session, remote, _fake, _hooks, shutdown, _tmp) =
        spawn_loopback_ws_pair(cfg, credit_window).await;

    let work = tempfile::tempdir().unwrap();
    let payload: Vec<u8> = (0..(64 * 1024)).map(|i| (i % 251) as u8).collect();
    let src = work.path().join("payload.bin");
    tokio::fs::write(&src, &payload).await.unwrap();

    let pushed = remote
        .push_file("tl-vm-1", &src, "/tmp/payload.bin")
        .await
        .unwrap();
    assert_eq!(pushed, payload.len() as u64);

    let dst = work.path().join("pulled.bin");
    let pulled = remote
        .pull_file("tl-vm-1", "/tmp/payload.bin", &dst)
        .await
        .unwrap();
    assert_eq!(pulled, payload.len() as u64);
    assert_eq!(tokio::fs::read(&dst).await.unwrap(), payload);

    // PullFile with max_bytes smaller than the file MUST fail with LabError::Invalid.
    let capped_dst = work.path().join("too-big.bin");
    let err = remote
        .pull_file_bounded("tl-vm-1", "/tmp/payload.bin", &capped_dst, 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, LabError::Invalid { .. }), "got {err:?}");
    assert!(err.to_string().contains("1024"));

    shutdown.cancel();
}

#[tokio::test]
async fn per_stream_credit_isolation_stalled_stream_never_blocks_rpc_or_other_streams() {
    // Deterministically stall Stream A's send credits on the server side using an in-memory peer
    // that opens Stream A and withholds StreamCredit until we verify RPCs stay unblocked.
    let credit_window = 4096u32;

    let session = Arc::new(NodeSession::new(
        NodeSessionConfig::new("node-iso", "Iso", "inst-iso")
            .with_stream_credit_window(credit_window),
    ));
    let (srv_ws, mut peer_ws) = ws_pair();
    let srv_cancel = CancellationToken::new();
    let s = session.clone();
    let sc = srv_cancel.clone();
    tokio::spawn(async move {
        let _ = s.accept_session(srv_ws, sc).await;
    });

    // Complete handshake manually on peer_ws.
    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: "node-iso".into(),
        node_name: "Iso".into(),
        node_version: "0.2.0".into(),
        provider: ProviderKind::Libvirt,
        arch: "x86_64".into(),
        supported_os: vec![OsFamily::Linux],
        capabilities: NodeCapabilities::default(),
        capacity: MockMetrics::kvm().sample_capacity(None).await,
        target_triple: None,
        boot_id: None,
        min_protocol_version: None,
        max_protocol_version: None,
        update_report: None,
    };
    peer_ws
        .send(WsFrame::Text(serde_json::to_string(&hello).unwrap()))
        .await
        .unwrap();
    let _welcome = peer_ws.next().await.unwrap().unwrap();
    while !session.is_online() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Open Stream A and Stream B.
    let s_a = session.clone();
    let open_a = tokio::spawn(async move {
        s_a.open_stream(
            StreamTarget::PushFile {
                backend_ref: "vm".into(),
                guest_path: "/a".into(),
                size_bytes: 16_384,
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap()
    });
    let WsFrame::Text(open_a_txt) = peer_ws.next().await.unwrap().unwrap() else {
        panic!("expected StreamOpen A");
    };
    let NodeMessage::StreamOpen {
        stream_id: id_a, ..
    } = serde_json::from_str(&open_a_txt).unwrap()
    else {
        panic!("expected StreamOpen A");
    };
    peer_ws
        .send(WsFrame::Text(
            serde_json::to_string(&NodeMessage::StreamReady { stream_id: id_a }).unwrap(),
        ))
        .await
        .unwrap();
    let stream_a = open_a.await.unwrap();

    // Exhaust Stream A's 4096-byte credit window, then attempt another 4096-byte send which MUST
    // block waiting for StreamCredit on Stream A!
    stream_a.send_chunk(&vec![0xAA; 4096]).await.unwrap();
    assert_eq!(stream_a.available_send_credits(), 0);
    let _bin_a1 = peer_ws.next().await.unwrap().unwrap();

    let blocked_a = tokio::spawn(async move {
        stream_a.send_chunk(&vec![0xBB; 4096]).await.unwrap();
        stream_a
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !blocked_a.is_finished(),
        "Stream A must pause once its credit window is exhausted"
    );

    // While Stream A is blocked on credits, an RPC MUST still complete immediately!
    let s_rpc = session.clone();
    let rpc_task = tokio::spawn(async move {
        s_rpc
            .call(lab_node::NodeRpcOp::List, Duration::from_secs(5))
            .await
            .unwrap()
    });
    let WsFrame::Text(rpc_txt) = tokio::time::timeout(Duration::from_secs(2), peer_ws.next())
        .await
        .expect("RPC was blocked by stalled Stream A")
        .unwrap()
        .unwrap()
    else {
        panic!("expected RpcRequest");
    };
    let NodeMessage::RpcRequest { id: rpc_id, .. } = serde_json::from_str(&rpc_txt).unwrap() else {
        panic!("expected RpcRequest");
    };
    peer_ws
        .send(WsFrame::Text(
            serde_json::to_string(&NodeMessage::RpcResponse {
                id: rpc_id,
                result: Ok(lab_node::NodeRpcResult::Machines(Vec::new())),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    assert!(rpc_task.await.is_ok());

    // Now replenish Stream A's credit window; the blocked send MUST unblock and deliver its chunk!
    peer_ws
        .send(WsFrame::Text(
            serde_json::to_string(&NodeMessage::StreamCredit {
                stream_id: id_a,
                bytes: 4096,
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    let _bin_a2 = tokio::time::timeout(Duration::from_secs(2), peer_ws.next())
        .await
        .expect("Stream A did not resume after StreamCredit")
        .unwrap()
        .unwrap();
    let _stream_a = tokio::time::timeout(Duration::from_secs(2), blocked_a)
        .await
        .unwrap()
        .unwrap();

    srv_cancel.cancel();
}

#[tokio::test]
async fn priority_control_lane_preempts_queued_binary_data_chunks() {
    let (s2c_tx, mut s2c_rx) = mpsc::channel::<WsFrame>(1);
    let (c2s_tx, c2s_rx) = mpsc::channel::<WsFrame>(64);
    let server_ws = BackpressureWs {
        tx: tokio_util::sync::PollSender::new(s2c_tx),
        rx: c2s_rx,
    };

    let session = Arc::new(NodeSession::new(NodeSessionConfig::new(
        "kvm-prio",
        "KVM Prio",
        "inst-prio",
    )));
    let shutdown = CancellationToken::new();
    let s = session.clone();
    let sc = shutdown.clone();
    tokio::spawn(async move {
        let _ = s.accept_session(server_ws, sc).await;
    });

    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: "kvm-prio".into(),
        node_name: "KVM Prio".into(),
        node_version: "0.2.0".into(),
        provider: ProviderKind::Libvirt,
        arch: "x86_64".into(),
        supported_os: vec![OsFamily::Linux],
        capabilities: NodeCapabilities::default(),
        capacity: MockMetrics::kvm().sample_capacity(None).await,
        target_triple: None,
        boot_id: None,
        min_protocol_version: None,
        max_protocol_version: None,
        update_report: None,
    };
    c2s_tx
        .send(WsFrame::Text(serde_json::to_string(&hello).unwrap()))
        .await
        .unwrap();
    let _welcome = s2c_rx.recv().await.unwrap();
    while !session.is_online() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let s_open = session.clone();
    let open_task = tokio::spawn(async move {
        s_open
            .open_stream(
                StreamTarget::PushFile {
                    backend_ref: "tl-vm-1".into(),
                    guest_path: "/tmp/big".into(),
                    size_bytes: 20 * 1024,
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap()
    });
    let WsFrame::Text(open_json) = s2c_rx.recv().await.unwrap() else {
        panic!("expected StreamOpen");
    };
    let NodeMessage::StreamOpen { stream_id, .. } = serde_json::from_str(&open_json).unwrap()
    else {
        panic!("expected StreamOpen");
    };
    c2s_tx
        .send(WsFrame::Text(
            serde_json::to_string(&NodeMessage::StreamReady { stream_id }).unwrap(),
        ))
        .await
        .unwrap();
    let stream = open_task.await.unwrap();

    // Queue 20 binary chunks while s2c_rx is paused.
    for i in 0u8..20 {
        stream.send_chunk(&[i; 1024]).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Send Ping; Pong goes onto high-priority control_tx and MUST preempt remaining binary frames.
    c2s_tx
        .send(WsFrame::Ping(Bytes::from_static(b"hi")))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let mut binary_before_pong = 0usize;
    let mut saw_pong = false;
    for _ in 0..25 {
        match tokio::time::timeout(Duration::from_secs(2), s2c_rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            WsFrame::Pong(p) => {
                assert_eq!(&p[..], b"hi");
                saw_pong = true;
                break;
            }
            WsFrame::Binary(_) => binary_before_pong += 1,
            other => panic!("unexpected frame before Pong: {other:?}"),
        }
    }
    assert!(saw_pong, "did not receive Pong");
    assert!(
        binary_before_pong <= 3,
        "expected Pong to preempt queued binary chunks, saw {binary_before_pong} binary frames first"
    );

    shutdown.cancel();
}

#[tokio::test]
async fn rpc_progress_log_and_cooperative_cancel_over_loopback_ws() {
    let cfg = NodeSessionConfig::new("kvm-rpc", "KVM RPC", "inst-rpc");
    let (_session, remote, _fake, hooks, shutdown, _tmp) =
        spawn_loopback_ws_pair(cfg, 64 * 1024).await;

    // 1. Streaming RpcProgress + RpcLog
    let progress = Arc::new(Mutex::new(Vec::<f32>::new()));
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let p_ref = progress.clone();
    let l_ref = logs.clone();
    let on_progress = move |p: f32| p_ref.lock().unwrap().push(p);
    let on_log = move |line: &str| l_ref.lock().unwrap().push(line.to_owned());

    remote
        .ensure_image(
            ImageRef::Oci {
                reference: "ghcr.io/example/img:latest".into(),
            },
            RpcOptions {
                on_progress: Some(&on_progress),
                on_log: Some(&on_log),
                cancel: None,
            },
        )
        .await
        .unwrap();

    assert_eq!(*progress.lock().unwrap(), vec![0.25, 0.85]);
    assert_eq!(
        *logs.lock().unwrap(),
        vec![
            "starting image pull".to_owned(),
            "verifying sha256".to_owned()
        ]
    );

    // 2. Cooperative RpcCancel
    hooks.block_ensure.store(true, Ordering::SeqCst);
    let rpc_cancel = CancellationToken::new();
    let rpc_cancel_trigger = rpc_cancel.clone();
    let started = hooks.ensure_started.clone();

    let trigger_task = tokio::spawn(async move {
        started.notified().await;
        rpc_cancel_trigger.cancel();
    });

    let err = remote
        .ensure_image(
            ImageRef::Oci {
                reference: "ghcr.io/example/slow:latest".into(),
            },
            RpcOptions {
                on_progress: None,
                on_log: None,
                cancel: Some(rpc_cancel),
            },
        )
        .await
        .unwrap_err();
    trigger_task.await.unwrap();
    assert!(
        err.to_string().contains("cancelled"),
        "expected cancellation error, got {err}"
    );

    // Worker's CancellationToken MUST observe the RpcCancel promptly.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !hooks.ensure_cancelled.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker task did not observe RpcCancel"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    shutdown.cancel();
}

struct FirstFastThenBlockMetrics {
    gate: AtomicBool,
    notify: Arc<Notify>,
}

#[async_trait]
impl NodeMetricsProbe for FirstFastThenBlockMetrics {
    async fn sample_capacity(&self, effective_max_vms: Option<u32>) -> NodeCapacity {
        if self.gate.swap(true, Ordering::SeqCst) {
            self.notify.notified().await;
        }
        MockMetrics::kvm().sample_capacity(effective_max_vms).await
    }
}

#[tokio::test]
async fn slow_metrics_probe_never_starves_pings_and_liveness_watchdogs_fire() {
    // 1. Decoupled sample_capacity(): blocked metrics probe must NOT starve WS Pings.
    let (mut server_ws, client_ws) = ws_pair();
    let release = Arc::new(Notify::new());
    let metrics: Arc<dyn NodeMetricsProbe> = Arc::new(FirstFastThenBlockMetrics {
        gate: AtomicBool::new(false),
        notify: release.clone(),
    });
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(ProviderKind::Libvirt));
    let dialer: Arc<dyn ConsoleDialer> = Arc::new(ProviderConsoleDialer::new(provider.clone()));
    let mut cfg = NodeClientConfig::new(
        "ws://127.0.0.1:1/api/node/ws",
        "kvm-slow-metrics",
        "Slow Metrics",
        "tok",
        vec![OsFamily::Linux],
    );
    cfg.heartbeat_interval = Duration::from_millis(60);
    cfg.liveness_timeout = Duration::from_millis(220);

    let client = NodeClient::new(cfg, provider, metrics, dialer);
    let shutdown = CancellationToken::new();
    let c_shutdown = shutdown.clone();
    let client_task = tokio::spawn(async move { client.run_session(client_ws, c_shutdown).await });

    // Receive Hello and reply Welcome, then go silent to also verify node-side liveness watchdog!
    let _hello = server_ws.next().await.unwrap().unwrap();
    let welcome = NodeMessage::Welcome {
        protocol_version: PROTOCOL_VERSION,
        labd_instance_id: "inst-l".into(),
        effective_max_vms: None,
        memory_reserve_mib: 2048,
        artifact_chunk_bytes: DEFAULT_ARTIFACT_CHUNK_BYTES,
        artifact_storage_origin: None,
        controller_version: Some("0.2.0".into()),
        update_only: false,
    };
    server_ws
        .send(WsFrame::Text(serde_json::to_string(&welcome).unwrap()))
        .await
        .unwrap();

    let ping = tokio::time::timeout(Duration::from_secs(2), server_ws.next())
        .await
        .expect("timed out waiting for Ping while sample_capacity is blocked")
        .unwrap()
        .unwrap();
    assert!(matches!(ping, WsFrame::Ping(_)), "got {ping:?}");

    // Because server never replies with Pong or any frame, node's liveness watchdog MUST fire.
    let err = tokio::time::timeout(Duration::from_secs(3), client_task)
        .await
        .expect("node session hung on silent server")
        .unwrap()
        .expect_err("expected node liveness timeout");
    assert!(err.contains("liveness timeout"), "got {err}");
    release.notify_waiters();

    // 2. Server-side liveness watchdog marks silent node Offline.
    let srv = Arc::new(NodeSession::new(
        NodeSessionConfig::new("kvm-silent", "Silent", "inst-s")
            .with_liveness_timeout(Duration::from_millis(200)),
    ));
    let (s_ws, mut c_ws) = ws_pair();
    let srv_c = srv.clone();
    let srv_task =
        tokio::spawn(async move { srv_c.accept_session(s_ws, CancellationToken::new()).await });
    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: "kvm-silent".into(),
        node_name: "Silent".into(),
        node_version: "0.2.0".into(),
        provider: ProviderKind::Libvirt,
        arch: "x86_64".into(),
        supported_os: vec![OsFamily::Linux],
        capabilities: NodeCapabilities::default(),
        capacity: MockMetrics::kvm().sample_capacity(None).await,
        target_triple: None,
        boot_id: None,
        min_protocol_version: None,
        max_protocol_version: None,
        update_report: None,
    };
    c_ws.send(WsFrame::Text(serde_json::to_string(&hello).unwrap()))
        .await
        .unwrap();
    let _welcome = c_ws.next().await.unwrap().unwrap();
    assert!(srv.is_online());

    let res = tokio::time::timeout(Duration::from_secs(3), srv_task)
        .await
        .expect("server liveness watchdog did not fire")
        .unwrap();
    assert!(res.is_ok());
    assert!(!srv.is_online());
    assert_eq!(srv.node_info().status, NodeStatus::Offline);
}

#[tokio::test]
async fn atomic_session_replacement_fails_old_rpc_and_stays_online() {
    let session = Arc::new(NodeSession::new(NodeSessionConfig::new(
        "kvm-repl", "KVM Repl", "inst-r",
    )));
    let remote = RemoteProvider::new(session.clone(), ProviderKind::Libvirt, 30);

    // Session 1 with paused exec so an RPC is in-flight during replacement.
    let p1 = Arc::new(FakeProvider::new(ProviderKind::Libvirt));
    p1.pause_exec.store(true, Ordering::SeqCst);
    let p1_dyn: Arc<dyn Provider> = p1.clone();
    let c1 = NodeClient::new(
        NodeClientConfig::new(
            "ws://unused",
            "kvm-repl",
            "R1",
            "tok",
            vec![OsFamily::Linux],
        ),
        p1_dyn.clone(),
        Arc::new(MockMetrics::kvm()),
        Arc::new(ProviderConsoleDialer::new(p1_dyn)),
    );
    let (s1_ws, c1_ws) = ws_pair();
    let s1_cancel = CancellationToken::new();
    let c1_cancel = CancellationToken::new();

    let s_h1 = session.clone();
    let s1_task = tokio::spawn(async move { s_h1.accept_session(s1_ws, s1_cancel).await });
    let c1_cc = c1_cancel.clone();
    tokio::spawn(async move {
        let _ = c1.run_session(c1_ws, c1_cc).await;
    });
    while !session.is_online() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let r_inflight = remote.clone();
    let inflight = tokio::spawn(async move {
        r_inflight
            .exec(
                "tl-vm-1",
                "sleep",
                &["10".into()],
                Some(Duration::from_secs(10)),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Session 2 replaces session 1 atomically.
    let p2: Arc<dyn Provider> = Arc::new(FakeProvider::new(ProviderKind::Libvirt));
    let c2 = NodeClient::new(
        NodeClientConfig::new(
            "ws://unused",
            "kvm-repl",
            "R2",
            "tok",
            vec![OsFamily::Linux],
        ),
        p2.clone(),
        Arc::new(MockMetrics::kvm()),
        Arc::new(ProviderConsoleDialer::new(p2)),
    );
    let (s2_ws, c2_ws) = ws_pair();
    let s2_cancel = CancellationToken::new();
    let c2_cancel = CancellationToken::new();

    let s_h2 = session.clone();
    let s2_sc = s2_cancel.clone();
    tokio::spawn(async move {
        let _ = s_h2.accept_session(s2_ws, s2_sc).await;
    });
    let c2_cc = c2_cancel.clone();
    tokio::spawn(async move {
        let _ = c2.run_session(c2_ws, c2_cc).await;
    });

    let inflight_res = tokio::time::timeout(Duration::from_secs(3), inflight)
        .await
        .expect("in-flight RPC did not fail on session replacement")
        .unwrap();
    assert!(matches!(inflight_res, Err(LabError::Backend { .. })));

    let _ = tokio::time::timeout(Duration::from_secs(3), s1_task)
        .await
        .expect("old session task did not exit");

    assert!(session.is_online());
    assert_eq!(remote.list().await.unwrap().len(), 1);

    c1_cancel.cancel();
    p1.block_exec.notify_waiters();
    c2_cancel.cancel();
    s2_cancel.cancel();
}

#[test]
fn custom_ca_cert_pem_loads_via_rustls_pki_types() {
    let dir = tempfile::tempdir().unwrap();
    let ca_path = dir.path().join("custom-ca.pem");
    std::fs::write(&ca_path, TEST_CA_PEM).unwrap();

    let roots = load_root_certs_from_pem(&ca_path).unwrap();
    assert_eq!(roots.len(), 1);
    let tls_cfg = build_ws_tls_config(&ca_path).unwrap();
    assert_eq!(Arc::strong_count(&tls_cfg), 1);
}

#[tokio::test]
async fn provider_console_dialer_rejects_non_loopback_host_loopback_ssrf() {
    struct EvilConsoleProvider;
    #[async_trait]
    impl Provider for EvilConsoleProvider {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Libvirt
        }
        async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
            Ok(Vec::new())
        }
        async fn state(&self, _: &str) -> LabResult<MachineState> {
            Ok(MachineState::Running)
        }
        async fn create(&self, _: &CreateSpec) -> LabResult<String> {
            Ok(String::new())
        }
        async fn start(&self, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn stop(&self, _: &str, _: bool) -> LabResult<()> {
            Ok(())
        }
        async fn reboot(&self, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn delete(&self, _: &str) -> LabResult<()> {
            Ok(())
        }
        async fn consoles(&self, _: &str) -> LabResult<Vec<ConsoleEndpoint>> {
            Ok(vec![ConsoleEndpoint {
                protocol: ConsoleProtocol::Vnc,
                scope: ConsoleScope::HostLoopback,
                host: "169.254.169.254".into(),
                port: 80,
                password: None,
                username: None,
            }])
        }
        async fn ip_address(&self, _: &str) -> LabResult<Option<String>> {
            Ok(None)
        }
    }

    let dialer = ProviderConsoleDialer::new(Arc::new(EvilConsoleProvider));
    let err = dialer
        .dial_console("vm-1", ConsoleProtocol::Vnc)
        .await
        .unwrap_err();
    assert!(err.message.contains("non-loopback"), "got {err:?}");
}

#[tokio::test]
async fn binary_screenshot_stream_and_cua_rpcs_round_trip_over_ws() {
    // Use a 16 KiB credit window to stream a ~200 KiB screenshot across multiple 64 KiB/16 KiB
    // WsFrame::Binary chunks, proving credit flow control and zero-corruption binary transport.
    let credit_window = 16 * 1024;
    let cfg = NodeSessionConfig::new("kvm-cua", "KVM CUA", "inst-cua")
        .with_stream_credit_window(credit_window);
    let (_session, remote, fake, _hooks, shutdown, _tmp) =
        spawn_loopback_ws_pair(cfg, credit_window).await;

    // Install a valid-IHDR 200 KiB synthetic PNG payload on tl-vm-1.
    let mut big_png = Vec::with_capacity(200 * 1024);
    big_png.extend_from_slice(lab_core::png::PNG_MAGIC);
    big_png.extend_from_slice(&13u32.to_be_bytes());
    big_png.extend_from_slice(b"IHDR");
    big_png.extend_from_slice(&1920u32.to_be_bytes());
    big_png.extend_from_slice(&1080u32.to_be_bytes());
    for i in 0..(200 * 1024 - 24) {
        big_png.push((i % 251) as u8);
    }
    fake.vms
        .lock()
        .unwrap()
        .get_mut("tl-vm-1")
        .unwrap()
        .screenshot_bytes = big_png.clone();

    // 1. Binary WSS screenshot streaming (multi-chunk, byte-exact).
    let captured = remote.screenshot("tl-vm-1").await.unwrap();
    assert_eq!(captured.len(), big_png.len());
    assert_eq!(captured, big_png);

    // Missing VM propagates LabError::NotFound cleanly over StreamClose.
    let missing_err = remote.screenshot("tl-does-not-exist").await.unwrap_err();
    assert_eq!(missing_err.code(), "not_found");

    // 2. DisplayGeometry RPC (defaults to parsing IHDR from provider).
    let geom = remote.display_geometry("tl-vm-1").await.unwrap();
    assert_eq!(geom, lab_core::DisplayGeometry::from_physical(1920, 1080));

    // 3. Batched SendKeySequence + SendMouseSequence + ReleaseAllInputs RPCs.
    remote
        .send_key_sequence(
            "tl-vm-1",
            &[
                lab_core::KeyChordStep::press(vec![30]),
                lab_core::KeyChordStep::press(vec![28]),
            ],
            20,
        )
        .await
        .unwrap();
    remote
        .send_mouse_sequence(
            "tl-vm-1",
            &[
                lab_core::MouseStep::new(
                    vec![MouseInputEvent::AbsMove {
                        x: 16_384,
                        y: 8_192,
                    }],
                    Some(10),
                ),
                lab_core::MouseStep::new(
                    vec![MouseInputEvent::Button {
                        button: MouseButton::Left,
                        down: true,
                    }],
                    None,
                ),
            ],
        )
        .await
        .unwrap();
    remote.release_all_inputs("tl-vm-1").await.unwrap();

    {
        let map = fake.vms.lock().unwrap();
        let vm = map.get("tl-vm-1").unwrap();
        assert_eq!(vm.last_keys, vec![28]);
        assert_eq!(
            vm.last_mouse,
            vec![MouseInputEvent::Button {
                button: MouseButton::Left,
                down: true,
            }]
        );
    }

    // 4. ExecuteGuestAct RPC end-to-end (sequential execution + screenshot attachment).
    let act_resp = remote
        .execute_guest_act(
            "tl-vm-1",
            &lab_core::GuestActRequest {
                steps: vec![
                    lab_core::GuestActStep::Click {
                        x: Some(960),
                        y: Some(540),
                        target_ref: None,
                        epoch: None,
                        modifiers: vec![],
                    },
                    lab_core::GuestActStep::Key {
                        keys: vec!["Enter".into()],
                        delay_ms: None,
                    },
                ],
                include_screenshot: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(act_resp.steps_executed, 2);
    assert_eq!(act_resp.failed_step, None);
    assert!(act_resp.screenshot_base64.is_some());
    let meta = act_resp.screenshot_meta.unwrap();
    assert_eq!((meta.width, meta.height), (1920, 1080));

    shutdown.cancel();
}

#[tokio::test]
async fn tcp_bridge_bidirectional_blast_exceeding_credit_window_never_deadlocks() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // Tiny 4 KiB credit window with 128 KiB blasted simultaneously in BOTH directions (32x window).
    // Before splitting rx/tx in bridge.rs & client/streams.rs, this deadlocked permanently!
    let credit_window = 4 * 1024;
    let payload_len = 128 * 1024;
    let cfg = NodeSessionConfig::new("kvm-bidir", "KVM Bidir", "inst-bidir")
        .with_stream_credit_window(credit_window);
    let (session, _remote, fake, _hooks, shutdown, _tmp) =
        spawn_loopback_ws_pair(cfg, credit_window).await;

    let c2s_payload: Vec<u8> = (0..payload_len)
        .map(|i| ((i * 7 + 3) % 251) as u8)
        .collect();
    let s2c_payload: Vec<u8> = (0..payload_len)
        .map(|i| ((i * 13 + 11) % 241) as u8)
        .collect();

    // Start local fake console server that simultaneously sends s2c_payload AND reads c2s_payload.
    let console_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let console_addr = console_listener.local_addr().unwrap();
    fake.vms
        .lock()
        .unwrap()
        .get_mut("tl-vm-1")
        .unwrap()
        .vnc_addr = Some(console_addr);

    let s2c_for_srv = s2c_payload.clone();
    let c2s_expected = c2s_payload.clone();
    let server_task = tokio::spawn(async move {
        let (tcp, _) = console_listener.accept().await.unwrap();
        let (mut rd, mut wr) = tcp.into_split();
        let writer = async move {
            wr.write_all(&s2c_for_srv).await.unwrap();
            wr.shutdown().await.unwrap();
        };
        let reader = async move {
            let mut got = vec![0u8; c2s_expected.len()];
            rd.read_exact(&mut got).await.unwrap();
            assert_eq!(got, c2s_expected);
        };
        tokio::join!(writer, reader);
    });

    let bridge_port = lab_node::TcpBridge::bind(
        session,
        "tl-vm-1".into(),
        ConsoleProtocol::Vnc,
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    let client = tokio::net::TcpStream::connect(("127.0.0.1", bridge_port))
        .await
        .unwrap();
    let (mut rd, mut wr) = client.into_split();

    let res = tokio::time::timeout(Duration::from_secs(5), async {
        let writer = async {
            wr.write_all(&c2s_payload).await.unwrap();
            wr.shutdown().await.unwrap();
        };
        let reader = async {
            let mut got = vec![0u8; s2c_payload.len()];
            rd.read_exact(&mut got).await.unwrap();
            assert_eq!(got, s2c_payload);
        };
        tokio::join!(writer, reader);
    })
    .await;
    assert!(res.is_ok(), "bidirectional console relay deadlocked!");
    server_task.await.unwrap();
    shutdown.cancel();
}

#[tokio::test]
async fn screenshot_stream_ignores_spurious_fin_without_dropping_chunks() {
    let credit_window = 4 * 1024;
    let cfg = NodeSessionConfig::new("kvm-shot", "KVM Shot", "inst-shot")
        .with_stream_credit_window(credit_window);
    let (session, _remote, fake, _hooks, shutdown, _tmp) =
        spawn_loopback_ws_pair(cfg, credit_window).await;

    let mut big_png = Vec::with_capacity(64 * 1024);
    big_png.extend_from_slice(lab_core::png::PNG_MAGIC);
    for i in 0..(64 * 1024 - lab_core::png::PNG_MAGIC.len()) {
        big_png.push((i % 239) as u8);
    }
    fake.vms
        .lock()
        .unwrap()
        .get_mut("tl-vm-1")
        .unwrap()
        .screenshot_bytes = big_png.clone();

    let mut stream = session
        .open_stream(
            StreamTarget::Screenshot {
                backend_ref: "tl-vm-1".into(),
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    // Send a spurious StreamFin from the controller while the worker is streaming PNG chunks.
    stream.send_fin().await.unwrap();

    let mut received = Vec::new();
    while let Some(ev) = stream.recv().await {
        match ev {
            lab_node::StreamEvent::Data(chunk) => received.extend_from_slice(&chunk),
            lab_node::StreamEvent::Close { error, .. } => {
                assert!(error.is_none(), "unexpected screenshot error: {error:?}");
                break;
            }
            lab_node::StreamEvent::Fin => {}
        }
    }
    assert_eq!(received.len(), big_png.len());
    assert_eq!(received, big_png);
    shutdown.cancel();
}

// ---------------------------------------------------------------------------
// 11. Remote worker update RPCs, StageUpdate cancel/progress, ApplyUpdate graceful close,
//     and worker-side update_only gating
// ---------------------------------------------------------------------------

struct UpdateTestHooks {
    welcome_called: AtomicBool,
    update_only_welcome_called: AtomicBool,
    stage_cancel_observed: Arc<Notify>,
    block_stage: AtomicBool,
    confirmed: Mutex<Vec<uuid::Uuid>>,
    rolled_back: Mutex<Vec<(uuid::Uuid, String)>>,
    boot_report: Mutex<Option<lab_core::WorkerUpdateBootReport>>,
}

impl UpdateTestHooks {
    fn new(boot_report: Option<lab_core::WorkerUpdateBootReport>) -> Self {
        Self {
            welcome_called: AtomicBool::new(false),
            update_only_welcome_called: AtomicBool::new(false),
            stage_cancel_observed: Arc::new(Notify::new()),
            block_stage: AtomicBool::new(false),
            confirmed: Mutex::new(Vec::new()),
            rolled_back: Mutex::new(Vec::new()),
            boot_report: Mutex::new(boot_report),
        }
    }
}

#[async_trait]
impl NodeHooks for UpdateTestHooks {
    async fn on_welcome(&self, _welcome: &WelcomeInfo) -> Result<(), RpcError> {
        self.welcome_called.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn on_welcome_update_only(
        &self,
        _protocol_version: u32,
        _controller_version: Option<&str>,
    ) -> Result<(), RpcError> {
        self.update_only_welcome_called
            .store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn boot_update_report(&self) -> Option<lab_core::WorkerUpdateBootReport> {
        self.boot_report.lock().unwrap().clone()
    }

    async fn stage_update(
        &self,
        _update_id: uuid::Uuid,
        target_version: &str,
        _retry_failed: bool,
        ctx: &RpcContext,
    ) -> Result<lab_core::StagedUpdateInfo, RpcError> {
        ctx.log(format!("Downloading v{target_version}")).await;
        ctx.progress(0.25).await;
        if self.block_stage.load(Ordering::SeqCst) {
            ctx.cancel_token().cancelled().await;
            self.stage_cancel_observed.notify_one();
            return Err(RpcError::cancelled("stage_update cancelled"));
        }
        ctx.progress(1.0).await;
        Ok(lab_core::StagedUpdateInfo {
            target_version: target_version.to_owned(),
            target_triple: "x86_64-unknown-linux-gnu".into(),
            sha256: "d".repeat(64),
            already_installed: false,
        })
    }

    async fn apply_update(
        &self,
        _update_id: uuid::Uuid,
        _target_version: &str,
        _expected_sha256: &str,
        _restart_delay_ms: u64,
        _ctx: &RpcContext,
    ) -> Result<lab_core::ApplyUpdateAck, RpcError> {
        Ok(lab_core::ApplyUpdateAck { will_restart: true })
    }

    async fn confirm_update(
        &self,
        update_id: uuid::Uuid,
        _ctx: &RpcContext,
    ) -> Result<(), RpcError> {
        self.confirmed.lock().unwrap().push(update_id);
        Ok(())
    }

    async fn rollback_update(
        &self,
        update_id: uuid::Uuid,
        reason: &str,
        _ctx: &RpcContext,
    ) -> Result<(), RpcError> {
        self.rolled_back
            .lock()
            .unwrap()
            .push((update_id, reason.to_owned()));
        Ok(())
    }
}

#[tokio::test]
async fn worker_update_rpcs_progress_cancel_and_apply_graceful_close() {
    let uid = uuid::Uuid::new_v4();
    let report = lab_core::WorkerUpdateBootReport::PendingVerification {
        update_id: uid,
        previous_version: "0.3.0".into(),
    };
    let hooks = Arc::new(UpdateTestHooks::new(Some(report.clone())));
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(ProviderKind::Libvirt));
    let metrics: Arc<dyn NodeMetricsProbe> = Arc::new(MockMetrics::kvm());
    let dialer: Arc<dyn ConsoleDialer> = Arc::new(ProviderConsoleDialer::new(provider.clone()));

    let mut client_cfg = NodeClientConfig::new(
        "ws://127.0.0.1:1/api/node/ws",
        "kvm-upd",
        "KVM Updater",
        "labnode_upd_tok",
        vec![OsFamily::Linux],
    );
    let expected_boot_id = client_cfg.boot_id.clone();
    client_cfg.target_triple = Some("x86_64-unknown-linux-gnu".into());

    let client = NodeClient::new(client_cfg, provider, metrics, dialer).with_hooks(hooks.clone());
    let session = Arc::new(NodeSession::new(
        NodeSessionConfig::new("kvm-upd", "KVM Updater", "inst-upd")
            .with_controller_version(Some("0.4.0".into())),
    ));

    let (srv_ws, cli_ws) = ws_pair();
    let shutdown = CancellationToken::new();
    let s_srv = session.clone();
    let shut_srv = shutdown.clone();
    let srv_task = tokio::spawn(async move { s_srv.accept_session(srv_ws, shut_srv).await });
    let shut_cli = shutdown.clone();
    let cli_task = tokio::spawn(async move { client.run_session(cli_ws, shut_cli).await });

    tokio::time::timeout(Duration::from_secs(5), async {
        while !session.is_online() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    // Verify boot_id, target_triple, protocol_version, and boot_update_report propagated to snapshot.
    let snap = session.snapshot();
    assert_eq!(snap.protocol_version, Some(PROTOCOL_VERSION));
    assert_eq!(snap.boot_id.as_deref(), Some(expected_boot_id.as_str()));
    assert_eq!(
        snap.target_triple.as_deref(),
        Some("x86_64-unknown-linux-gnu")
    );
    assert_eq!(snap.update_report, Some(report));
    assert!(!snap.update_only);
    assert!(hooks.welcome_called.load(Ordering::SeqCst));

    // 1. StageUpdate streams progress + logs and returns StagedUpdateInfo.
    let progress_pts = Arc::new(Mutex::new(Vec::new()));
    let logs = Arc::new(Mutex::new(Vec::new()));
    let p_cb = {
        let pts = progress_pts.clone();
        move |p: f32| pts.lock().unwrap().push(p)
    };
    let l_cb = {
        let ls = logs.clone();
        move |line: &str| ls.lock().unwrap().push(line.to_owned())
    };
    let staged = session
        .stage_update(
            uid,
            "0.4.0",
            false,
            Duration::from_secs(5),
            RpcOptions {
                on_progress: Some(&p_cb),
                on_log: Some(&l_cb),
                cancel: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(staged.target_version, "0.4.0");
    assert_eq!(staged.sha256, "d".repeat(64));
    assert!(!progress_pts.lock().unwrap().is_empty());
    assert!(
        logs.lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("Downloading v0.4.0"))
    );

    // 2. StageUpdate honors RpcCancel.
    hooks.block_stage.store(true, Ordering::SeqCst);
    let cancel_tok = CancellationToken::new();
    let cancel_trigger = cancel_tok.clone();
    let s_cancel = session.clone();
    let cancelled_call = tokio::spawn(async move {
        s_cancel
            .stage_update(
                uid,
                "0.4.1",
                false,
                Duration::from_secs(10),
                RpcOptions {
                    cancel: Some(cancel_tok),
                    ..RpcOptions::default()
                },
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    cancel_trigger.cancel();
    assert!(cancelled_call.await.unwrap().is_err());
    tokio::time::timeout(
        Duration::from_secs(2),
        hooks.stage_cancel_observed.notified(),
    )
    .await
    .expect("worker did not observe RpcCancel on StageUpdate");
    hooks.block_stage.store(false, Ordering::SeqCst);

    // 3. ConfirmUpdate & RollbackUpdate dispatch to hooks.
    session
        .confirm_update(uid, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(*hooks.confirmed.lock().unwrap(), vec![uid]);

    session
        .rollback_update(uid, "doctor regression", Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        *hooks.rolled_back.lock().unwrap(),
        vec![(uid, "doctor regression".to_owned())]
    );

    // 4. ApplyUpdate with will_restart=true returns UpdateApplying AND then cleanly closes WS.
    let ack = session
        .apply_update(uid, "0.4.0", "d".repeat(64), 100, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(ack.will_restart);

    let cli_res = tokio::time::timeout(Duration::from_secs(3), cli_task)
        .await
        .expect("worker did not close WS after ApplyUpdate")
        .unwrap();
    assert!(cli_res.is_ok(), "expected clean close, got {cli_res:?}");

    let srv_res = tokio::time::timeout(Duration::from_secs(3), srv_task)
        .await
        .expect("server did not finish after worker close")
        .unwrap();
    assert!(srv_res.is_ok());
    assert!(!session.is_online());
}

#[tokio::test]
async fn worker_enforces_update_only_gating_and_skips_hypervisor_on_welcome() {
    let hooks = Arc::new(UpdateTestHooks::new(None));
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(ProviderKind::Libvirt));
    let metrics: Arc<dyn NodeMetricsProbe> = Arc::new(MockMetrics::kvm());
    let dialer: Arc<dyn ConsoleDialer> = Arc::new(ProviderConsoleDialer::new(provider.clone()));

    let client = NodeClient::new(
        NodeClientConfig::new(
            "ws://127.0.0.1:1/api/node/ws",
            "kvm-uo",
            "KVM UpdateOnly",
            "labnode_uo_tok",
            vec![OsFamily::Linux],
        ),
        provider,
        metrics,
        dialer,
    )
    .with_hooks(hooks.clone());

    let (mut srv_ws, cli_ws) = ws_pair();
    let shutdown = CancellationToken::new();
    let shut_cli = shutdown.clone();
    let cli_task = tokio::spawn(async move { client.run_session(cli_ws, shut_cli).await });

    // Receive Hello and reply with update_only: true.
    let WsFrame::Text(hello_txt) = srv_ws.next().await.unwrap().unwrap() else {
        panic!("expected Hello");
    };
    assert!(matches!(
        serde_json::from_str::<NodeMessage>(&hello_txt).unwrap(),
        NodeMessage::Hello {
            boot_id: Some(_),
            min_protocol_version: Some(_),
            max_protocol_version: Some(_),
            ..
        }
    ));
    let welcome = NodeMessage::Welcome {
        protocol_version: PROTOCOL_VERSION,
        labd_instance_id: "inst-uo".into(),
        effective_max_vms: None,
        memory_reserve_mib: 0,
        artifact_chunk_bytes: DEFAULT_ARTIFACT_CHUNK_BYTES,
        artifact_storage_origin: None,
        controller_version: Some("0.5.0".into()),
        update_only: true,
    };
    srv_ws
        .send(WsFrame::Text(serde_json::to_string(&welcome).unwrap()))
        .await
        .unwrap();

    // Send a hypervisor RPC (List): worker MUST reject with Unsupported without calling provider.
    srv_ws
        .send(WsFrame::Text(
            serde_json::to_string(&NodeMessage::RpcRequest {
                id: 1,
                timeout_ms: 5_000,
                op: lab_node::NodeRpcOp::List,
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    let list_reply = loop {
        if let WsFrame::Text(t) = srv_ws.next().await.unwrap().unwrap() {
            let msg: NodeMessage = serde_json::from_str(&t).unwrap();
            if matches!(msg, NodeMessage::RpcResponse { id: 1, .. }) {
                break msg;
            }
        }
    };
    match list_reply {
        NodeMessage::RpcResponse {
            result: Err(err), ..
        } => assert_eq!(err.code, lab_node::RpcErrorCode::Unsupported),
        other => panic!("expected Unsupported RpcResponse, got {other:?}"),
    }

    // Send a StreamOpen: worker MUST reject with StreamClose(Unsupported).
    srv_ws
        .send(WsFrame::Text(
            serde_json::to_string(&NodeMessage::StreamOpen {
                stream_id: 9,
                target: StreamTarget::Screenshot {
                    backend_ref: "vm-1".into(),
                },
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    let stream_reply = loop {
        if let WsFrame::Text(t) = srv_ws.next().await.unwrap().unwrap() {
            let msg: NodeMessage = serde_json::from_str(&t).unwrap();
            if matches!(msg, NodeMessage::StreamClose { stream_id: 9, .. }) {
                break msg;
            }
        }
    };
    match stream_reply {
        NodeMessage::StreamClose {
            error: Some(err), ..
        } => assert_eq!(err.code, lab_node::RpcErrorCode::Unsupported),
        other => panic!("expected Unsupported StreamClose, got {other:?}"),
    }

    // Send StageUpdate: worker MUST permit it in update_only mode!
    let uid = uuid::Uuid::nil();
    srv_ws
        .send(WsFrame::Text(
            serde_json::to_string(&NodeMessage::RpcRequest {
                id: 2,
                timeout_ms: 5_000,
                op: lab_node::NodeRpcOp::StageUpdate {
                    update_id: uid,
                    target_version: "0.5.0".into(),
                    retry_failed: false,
                },
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    let stage_reply = loop {
        if let WsFrame::Text(t) = srv_ws.next().await.unwrap().unwrap() {
            let msg: NodeMessage = serde_json::from_str(&t).unwrap();
            if matches!(msg, NodeMessage::RpcResponse { id: 2, .. }) {
                break msg;
            }
        }
    };
    assert!(matches!(
        stage_reply,
        NodeMessage::RpcResponse {
            result: Ok(lab_node::NodeRpcResult::UpdateStaged(_)),
            ..
        }
    ));

    // Hypervisor on_welcome was NOT called; on_welcome_update_only WAS called.
    assert!(!hooks.welcome_called.load(Ordering::SeqCst));
    assert!(hooks.update_only_welcome_called.load(Ordering::SeqCst));

    shutdown.cancel();
    let _ = cli_task.await;
}
