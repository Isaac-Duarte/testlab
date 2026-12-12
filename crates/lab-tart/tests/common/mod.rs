#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{Sink, Stream};
use lab_core::{
    CloneSpec, CreateSpec, DiscoveredMachine, ExecOutput, MachineState, NodeCapacity, OsFamily,
    Ownership, ProviderKind, Resources, Snapshot,
};
use lab_node::{
    NodeClient, NodeClientConfig, NodeSession, NodeSessionConfig, RemoteProvider, WsFrame,
};
use lab_tart::node::{
    HostMetrics, NetworkMode, NodeConfig, TartRunner, VncMode, validate_safe_ident,
};
use lab_tart::{
    ConsoleInfo, LocalTartProvider, MacNodeMetricsProbe, RpcError, TartConsoleDialer,
    TartWelcomeHooks,
};
use tempfile::TempDir;
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

/// In-memory duplex [`WsFrame`] transport implementing `Stream + Sink` for tests.
pub(crate) struct MemWs {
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

/// Create a connected pair of in-memory WebSocket endpoints `(server_end, client_end)`.
pub(crate) fn ws_pair() -> (MemWs, MemWs) {
    let (a_tx, b_rx) = mpsc::channel(256);
    let (b_tx, a_rx) = mpsc::channel(256);
    (MemWs { tx: a_tx, rx: a_rx }, MemWs { tx: b_tx, rx: b_rx })
}

pub(crate) struct MockMetrics;

#[async_trait]
impl HostMetrics for MockMetrics {
    async fn sample(
        &self,
        max_vms: u32,
        running_vms: u32,
        cached_images: Vec<String>,
    ) -> NodeCapacity {
        NodeCapacity {
            hostname: "macbook-test.local".into(),
            memory_total_mib: 49_152,
            memory_available_mib: 32_768,
            memory_reserved_mib: 8_192,
            disk_total_gib: 1000,
            disk_free_gib: 500,
            cpu_threads: 14,
            max_vms,
            running_vms,
            cached_images,
        }
    }
}

#[derive(Clone)]
struct MockVm {
    owner_instance: Option<String>,
    state: MachineState,
    resources: Resources,
    vnc_addr: Option<SocketAddr>,
    vnc_password: Option<String>,
    snapshots: HashMap<String, Snapshot>,
    guest_files: HashMap<String, Vec<u8>>,
}

/// Stateful in-memory [`TartRunner`] for integration testing on Linux CI.
pub(crate) struct MockTartRunner {
    staging_root: TempDir,
    vms: Mutex<HashMap<String, MockVm>>,
    cached_images: Vec<String>,
    suspendable: bool,
    /// Optional barrier to pause `exec` calls so tests can observe in-flight RPCs during reconnect.
    pub block_exec: Arc<Notify>,
    pub pause_exec: std::sync::atomic::AtomicBool,
}

impl MockTartRunner {
    pub(crate) fn new() -> Self {
        Self::with_suspendable(true)
    }

    pub(crate) fn with_suspendable(suspendable: bool) -> Self {
        let mut vms = HashMap::new();
        // Pre-populate a VM belonging to a DIFFERENT labd instance to verify ADR-0003 isolation.
        vms.insert(
            "tl-other-mac-9999".into(),
            MockVm {
                owner_instance: Some("other-labd-instance".into()),
                state: MachineState::Stopped,
                resources: Resources {
                    vcpus: 4,
                    memory_mib: 8192,
                    disk_gib: 50,
                },
                vnc_addr: None,
                vnc_password: None,
                snapshots: HashMap::new(),
                guest_files: HashMap::new(),
            },
        );
        // Pre-populate an unmanaged Tart VM.
        vms.insert(
            "personal-dev-vm".into(),
            MockVm {
                owner_instance: None,
                state: MachineState::Stopped,
                resources: Resources {
                    vcpus: 4,
                    memory_mib: 8192,
                    disk_gib: 50,
                },
                vnc_addr: None,
                vnc_password: None,
                snapshots: HashMap::new(),
                guest_files: HashMap::new(),
            },
        );

        Self {
            staging_root: TempDir::new().unwrap(),
            vms: Mutex::new(vms),
            cached_images: vec!["ghcr.io/cirruslabs/macos-tahoe-base:latest".into()],
            suspendable,
            block_exec: Arc::new(Notify::new()),
            pause_exec: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn guest_file_bytes(&self, vm: &str, path: &str) -> Option<Vec<u8>> {
        self.vms
            .lock()
            .unwrap()
            .get(vm)
            .and_then(|v| v.guest_files.get(path).cloned())
    }
}

async fn spawn_mock_vnc_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                // Send an RFB 3.8 banner. If the peer replies with an RFB client banner
                // ("RFB 003."), run a real loopback RFB 3.8 server (VNC DES auth, 4x2 BGRA
                // framebuffer, KeyEvent & PointerEvent sink); otherwise fall back to raw echo
                // mode for the TcpBridge relay test.
                if stream.write_all(lab_rfb::RFB_VERSION_3_8).await.is_err() {
                    return;
                }
                let mut first = [0u8; 4096];
                let Ok(n) = stream.read(&mut first).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                if n >= 12 && first.starts_with(b"RFB 003.") {
                    // Security Type 2 (VNC DES auth with "mock-vnc-passphrase").
                    if stream.write_all(&[1, 2]).await.is_err() {
                        return;
                    }
                    let Ok(chosen) = stream.read_u8().await else {
                        return;
                    };
                    if chosen != 2 {
                        return;
                    }
                    let challenge = [0x5au8; 16];
                    if stream.write_all(&challenge).await.is_err() {
                        return;
                    }
                    let mut resp = [0u8; 16];
                    if stream.read_exact(&mut resp).await.is_err() {
                        return;
                    }
                    let expected =
                        lab_rfb::vnc_des_encrypt_challenge(b"mock-vnc-passphrase", &challenge);
                    if resp != expected {
                        let _ = stream.write_all(&1u32.to_be_bytes()).await;
                        return;
                    }
                    if stream.write_all(&0u32.to_be_bytes()).await.is_err() {
                        return;
                    }
                    // ClientInit
                    if stream.read_u8().await.is_err() {
                        return;
                    }
                    // ServerInit (4x2 framebuffer)
                    let mut init = Vec::new();
                    init.extend_from_slice(&4u16.to_be_bytes());
                    init.extend_from_slice(&2u16.to_be_bytes());
                    init.extend_from_slice(&lab_rfb::PixelFormat::bgra32_le().to_wire());
                    init.extend_from_slice(&9u32.to_be_bytes());
                    init.extend_from_slice(b"mock-tart");
                    if stream.write_all(&init).await.is_err() {
                        return;
                    }
                    // Handle RFB client messages
                    while let Ok(msg) = stream.read_u8().await {
                        match msg {
                            0 => {
                                let mut b = [0u8; 19];
                                if stream.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                            }
                            2 => {
                                let _ = stream.read_u8().await;
                                let Ok(cnt) = stream.read_u16().await else {
                                    break;
                                };
                                let mut b = vec![0u8; usize::from(cnt) * 4];
                                if stream.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                            }
                            3 => {
                                let mut req = [0u8; 9];
                                if stream.read_exact(&mut req).await.is_err() {
                                    break;
                                }
                                let mut out = Vec::new();
                                out.push(0);
                                out.push(0);
                                out.extend_from_slice(&1u16.to_be_bytes());
                                out.extend_from_slice(&0u16.to_be_bytes());
                                out.extend_from_slice(&0u16.to_be_bytes());
                                out.extend_from_slice(&4u16.to_be_bytes());
                                out.extend_from_slice(&2u16.to_be_bytes());
                                out.extend_from_slice(&0i32.to_be_bytes());
                                // 8 BGRA pixels (B=0x10, G=0x20, R=0x30, X=0xff)
                                for _ in 0..8 {
                                    out.extend_from_slice(&[0x10, 0x20, 0x30, 0xff]);
                                }
                                if stream.write_all(&out).await.is_err() {
                                    break;
                                }
                            }
                            4 => {
                                let mut b = [0u8; 7];
                                if stream.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                            }
                            5 => {
                                let mut b = [0u8; 5];
                                if stream.read_exact(&mut b).await.is_err() {
                                    break;
                                }
                            }
                            _ => break,
                        }
                    }
                    return;
                }

                // Echo mode for raw TcpBridge relay tests.
                if stream.write_all(&first[..n]).await.is_err() {
                    return;
                }
                let mut buf = [0u8; 4096];
                while let Ok(m) = stream.read(&mut buf).await {
                    if m == 0 {
                        break;
                    }
                    if stream.write_all(&buf[..m]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    addr
}

#[async_trait]
impl TartRunner for MockTartRunner {
    async fn list(&self, labd_instance_id: &str) -> Result<Vec<DiscoveredMachine>, RpcError> {
        let map = self.vms.lock().unwrap();
        let mut out = Vec::new();
        for (name, vm) in map.iter() {
            if lab_tart::node::is_snapshot_clone(name) {
                continue;
            }
            let ownership = match vm.owner_instance.as_deref() {
                Some(id) if id == labd_instance_id => Ownership::Ours,
                Some(_) => continue,
                None => Ownership::Unmanaged,
            };
            out.push(DiscoveredMachine {
                backend_ref: name.clone(),
                state: vm.state,
                resources: vm.resources.clone(),
                os_hint: Some(OsFamily::MacOs),
                managed: ownership == Ownership::Ours,
                ownership,
                disk_used_bytes: Some(20 * (1 << 30)),
            });
        }
        Ok(out)
    }

    async fn vm_ownership(
        &self,
        backend_ref: &str,
        labd_instance_id: &str,
    ) -> Result<lab_tart::node::VmOwnership, RpcError> {
        let map = self.vms.lock().unwrap();
        Ok(
            match map
                .get(backend_ref)
                .and_then(|v| v.owner_instance.as_deref())
            {
                Some(id) if id == labd_instance_id => lab_tart::node::VmOwnership::Ours,
                Some(id) => lab_tart::node::VmOwnership::Foreign {
                    instance_id: id.to_owned(),
                },
                None => lab_tart::node::VmOwnership::Unmanaged,
            },
        )
    }

    async fn cached_oci_images(&self) -> Vec<String> {
        self.cached_images.clone()
    }

    async fn running_vm_count(&self) -> u32 {
        self.vms
            .lock()
            .unwrap()
            .values()
            .filter(|v| v.state == MachineState::Running)
            .count() as u32
    }

    async fn state(&self, backend_ref: &str) -> Result<MachineState, RpcError> {
        self.vms
            .lock()
            .unwrap()
            .get(backend_ref)
            .map(|v| v.state)
            .ok_or_else(|| RpcError::not_found(backend_ref))
    }

    async fn create(&self, spec: &CreateSpec, labd_instance_id: &str) -> Result<String, RpcError> {
        if spec.base_image.is_none() {
            return Err(RpcError::invalid("missing base_image", None));
        }
        let mut map = self.vms.lock().unwrap();
        map.insert(
            spec.backend_name.clone(),
            MockVm {
                owner_instance: Some(labd_instance_id.to_owned()),
                state: MachineState::Stopped,
                resources: spec.resources.clone(),
                vnc_addr: None,
                vnc_password: None,
                snapshots: HashMap::new(),
                guest_files: HashMap::new(),
            },
        );
        Ok(spec.backend_name.clone())
    }

    async fn clone_machine(
        &self,
        spec: &CloneSpec,
        labd_instance_id: &str,
    ) -> Result<String, RpcError> {
        validate_safe_ident(&spec.source_backend_ref, "source VM name")?;
        validate_safe_ident(&spec.target_backend_name, "target VM name")?;
        if let Some(snap) = spec.snapshot.as_deref() {
            validate_safe_ident(snap, "snapshot name")?;
        }
        let mut map = self.vms.lock().unwrap();
        let src = map
            .get(&spec.source_backend_ref)
            .ok_or_else(|| RpcError::not_found(&spec.source_backend_ref))?;
        if let Some(snap) = spec.snapshot.as_deref() {
            if !src.snapshots.contains_key(snap) {
                return Err(RpcError::not_found(format!(
                    "Snapshot {snap:?} for {}",
                    spec.source_backend_ref
                )));
            }
        } else if src.state == MachineState::Hibernated {
            return Err(RpcError::conflict(
                format!(
                    "{} is hibernated and can't be cloned right now",
                    spec.source_backend_ref
                ),
                Some(
                    "Resume and stop it, use Force stop to discard its saved state, or clone from an offline snapshot.",
                ),
            ));
        } else if src.state != MachineState::Stopped {
            return Err(RpcError::conflict(
                format!("{} must be stopped before cloning", spec.source_backend_ref),
                Some("Stop the macOS machine first, or clone from an offline snapshot."),
            ));
        }
        let resources = spec
            .resources
            .clone()
            .unwrap_or_else(|| src.resources.clone());
        let guest_files = src.guest_files.clone();
        map.insert(
            spec.target_backend_name.clone(),
            MockVm {
                owner_instance: Some(labd_instance_id.to_owned()),
                state: MachineState::Stopped,
                resources,
                vnc_addr: None,
                vnc_password: None,
                snapshots: HashMap::new(),
                guest_files,
            },
        );
        Ok(spec.target_backend_name.clone())
    }

    async fn start(&self, backend_ref: &str, max_vms: u32) -> Result<(), RpcError> {
        {
            let map = self.vms.lock().unwrap();
            let vm = map
                .get(backend_ref)
                .ok_or_else(|| RpcError::not_found(backend_ref))?;
            if vm.state == MachineState::Running {
                return Ok(());
            }
            let active = map
                .values()
                .filter(|v| v.state == MachineState::Running)
                .count() as u32;
            if active >= max_vms {
                return Err(RpcError::capacity(
                    format!("Mac node at limit of {max_vms} VM(s)"),
                    Some("Stop another macOS VM first."),
                ));
            }
        }
        let addr = spawn_mock_vnc_server().await;
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        vm.state = MachineState::Running;
        vm.vnc_addr = Some(addr);
        vm.vnc_password = Some("mock-vnc-passphrase".into());
        Ok(())
    }

    async fn stop(
        &self,
        backend_ref: &str,
        force: bool,
        _timeout_secs: u64,
    ) -> Result<(), RpcError> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        if vm.state == MachineState::Hibernated && !force {
            return Err(RpcError::conflict(
                format!("{backend_ref} is hibernated"),
                Some("Start it to resume, or use Force stop to discard its saved state."),
            ));
        }
        vm.state = MachineState::Stopped;
        vm.vnc_addr = None;
        vm.vnc_password = None;
        Ok(())
    }

    async fn hibernate(&self, backend_ref: &str) -> Result<(), RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        if !self.suspendable {
            return Err(RpcError::unsupported(
                "Hibernating macOS VMs",
                Some("Enable suspendable = true in lab-tart-node.toml."),
            ));
        }
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        match vm.state {
            MachineState::Hibernated => Ok(()),
            MachineState::Running => {
                vm.state = MachineState::Hibernated;
                vm.vnc_addr = None;
                vm.vnc_password = None;
                Ok(())
            }
            _ => Err(RpcError::conflict(
                format!("{backend_ref} is not running"),
                Some("Only running macOS machines can be hibernated."),
            )),
        }
    }

    async fn discard_saved_state(&self, backend_ref: &str) -> Result<(), RpcError> {
        validate_safe_ident(backend_ref, "VM name")?;
        let mut map = self.vms.lock().unwrap();
        if let Some(vm) = map.get_mut(backend_ref)
            && vm.state == MachineState::Hibernated
        {
            vm.state = MachineState::Stopped;
            vm.vnc_addr = None;
            vm.vnc_password = None;
        }
        Ok(())
    }

    async fn reboot(&self, backend_ref: &str) -> Result<(), RpcError> {
        let map = self.vms.lock().unwrap();
        if !map.contains_key(backend_ref) {
            return Err(RpcError::not_found(backend_ref));
        }
        Ok(())
    }

    async fn delete(&self, backend_ref: &str) -> Result<(), RpcError> {
        let mut map = self.vms.lock().unwrap();
        map.remove(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        Ok(())
    }

    async fn snapshots(&self, backend_ref: &str) -> Result<Vec<Snapshot>, RpcError> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        Ok(vm.snapshots.values().cloned().collect())
    }

    async fn snapshot(
        &self,
        backend_ref: &str,
        name: &str,
        description: &str,
    ) -> Result<(), RpcError> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        if vm.state != MachineState::Stopped {
            return Err(RpcError::unsupported(
                "Live snapshots while macOS is running",
                Some("Stop the VM first."),
            ));
        }
        vm.snapshots.insert(
            name.to_owned(),
            Snapshot {
                name: name.to_owned(),
                description: description.to_owned(),
                created_at: OffsetDateTime::now_utc(),
                is_current: false,
                created_by: None,
                size_bytes: None,
                packs_snapshot: Vec::new(),
                clean_packs: Vec::new(),
            },
        );
        Ok(())
    }

    async fn revert(&self, backend_ref: &str, name: &str) -> Result<(), RpcError> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        if !vm.snapshots.contains_key(name) {
            return Err(RpcError::not_found(name));
        }
        Ok(())
    }

    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> Result<(), RpcError> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        vm.snapshots.remove(name);
        Ok(())
    }

    async fn console_info(&self, backend_ref: &str) -> Result<ConsoleInfo, RpcError> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        Ok(ConsoleInfo {
            available: vm.vnc_addr.is_some(),
            password: vm.vnc_password.clone(),
        })
    }

    async fn vnc_endpoint(&self, backend_ref: &str) -> Result<SocketAddr, RpcError> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        vm.vnc_addr
            .ok_or_else(|| RpcError::conflict("VM is not running with VNC", None))
    }

    async fn ip_address(&self, backend_ref: &str) -> Result<Option<String>, RpcError> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        Ok((vm.state == MachineState::Running).then(|| "192.168.64.12".into()))
    }

    async fn guest_ping(&self, backend_ref: &str) -> Result<bool, RpcError> {
        let map = self.vms.lock().unwrap();
        let vm = map
            .get(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        Ok(vm.state == MachineState::Running)
    }

    async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        _timeout_secs: u64,
    ) -> Result<ExecOutput, RpcError> {
        if self.pause_exec.load(std::sync::atomic::Ordering::SeqCst) {
            self.block_exec.notified().await;
        }
        let map = self.vms.lock().unwrap();
        if !map.contains_key(backend_ref) {
            return Err(RpcError::not_found(backend_ref));
        }
        Ok(ExecOutput {
            exit_code: 0,
            stdout: format!("{program} {}", args.join(" ")),
            stderr: String::new(),
        })
    }

    async fn push_staged_file(
        &self,
        backend_ref: &str,
        staged_host_path: &Path,
        guest_path: &str,
    ) -> Result<u64, RpcError> {
        if let Ok(meta) = tokio::fs::metadata(staged_host_path).await {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = meta.permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "staged push file must be 0600, got {mode:o}");
            }
            let _ = meta;
        }
        let bytes = tokio::fs::read(staged_host_path)
            .await
            .map_err(|e| RpcError::backend(format!("read staged: {e}"), None))?;
        let len = bytes.len() as u64;
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        vm.guest_files.insert(guest_path.to_owned(), bytes);
        Ok(len)
    }

    async fn pull_to_staged_file(
        &self,
        backend_ref: &str,
        guest_path: &str,
        staged_host_path: &Path,
    ) -> Result<u64, RpcError> {
        let bytes = {
            let map = self.vms.lock().unwrap();
            let vm = map
                .get(backend_ref)
                .ok_or_else(|| RpcError::not_found(backend_ref))?;
            vm.guest_files
                .get(guest_path)
                .cloned()
                .ok_or_else(|| RpcError::not_found(guest_path))?
        };
        if let Some(parent) = staged_host_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| RpcError::backend(format!("mkdir staged: {e}"), None))?;
        }
        tokio::fs::write(staged_host_path, &bytes)
            .await
            .map_err(|e| RpcError::backend(format!("write staged: {e}"), None))?;
        Ok(bytes.len() as u64)
    }

    fn staging_dir(&self, backend_ref: &str) -> PathBuf {
        self.staging_root.path().join(backend_ref)
    }

    async fn screenshot(&self, _backend_ref: &str) -> Result<Vec<u8>, RpcError> {
        Err(RpcError::unsupported("Screenshots on macOS", None))
    }

    async fn resize(&self, backend_ref: &str, resources: &Resources) -> Result<(), RpcError> {
        let mut map = self.vms.lock().unwrap();
        let vm = map
            .get_mut(backend_ref)
            .ok_or_else(|| RpcError::not_found(backend_ref))?;
        if vm.state != MachineState::Stopped {
            return Err(RpcError::conflict("VM must be stopped to resize", None));
        }
        vm.resources = resources.clone();
        Ok(())
    }

    async fn pre_pull(&self, _oci_image: &str) -> Result<(), RpcError> {
        Ok(())
    }
}

pub(crate) fn test_node_config(max_vms: u32) -> NodeConfig {
    NodeConfig {
        max_vms,
        memory_reserve_mib: 8192,
        tart_bin: "tart".into(),
        data_dir: PathBuf::from("/tmp/lab-tart-test"),
        display: "1440x900".into(),
        vnc_mode: VncMode::Experimental,
        network_mode: NetworkMode::default(),
        suspendable: true,
    }
}

pub(crate) struct ConnectedHarness {
    pub hub: Arc<NodeSession>,
    pub provider: RemoteProvider,
    pub runner: Arc<MockTartRunner>,
    pub server_shutdown: CancellationToken,
    pub client_shutdown: CancellationToken,
}

pub(crate) async fn spawn_connected_pair(max_vms: u32) -> ConnectedHarness {
    spawn_connected_pair_with_suspendable(max_vms, true).await
}

pub(crate) async fn spawn_connected_pair_with_suspendable(
    max_vms: u32,
    suspendable: bool,
) -> ConnectedHarness {
    let session_cfg = NodeSessionConfig::new("mac-node", "MacBook Pro", "labd-instance-a")
        .with_expected_provider(ProviderKind::Tart)
        .with_max_vms(Some(max_vms))
        .with_memory_reserve_mib(8192);
    let hub = Arc::new(NodeSession::new(session_cfg));
    let provider = RemoteProvider::new(hub.clone(), ProviderKind::Tart, 30);
    let runner = Arc::new(MockTartRunner::with_suspendable(suspendable));
    let local_provider = Arc::new(LocalTartProvider::new(runner.clone(), max_vms));
    let host_metrics: Arc<dyn HostMetrics> = Arc::new(MockMetrics);
    let metrics = Arc::new(MacNodeMetricsProbe::new(
        runner.clone(),
        host_metrics,
        max_vms,
        suspendable,
    ));
    let dialer = Arc::new(TartConsoleDialer::new(local_provider.clone()));
    let hooks = Arc::new(TartWelcomeHooks::new(
        local_provider.clone(),
        Some(metrics.clone()),
    ));
    let mut client_cfg = NodeClientConfig::new(
        "wss://testlab.example.test/api/node/ws",
        "mac-node",
        "Test MacBook",
        "labnode_deadbeef_testtoken",
        vec![OsFamily::MacOs],
    );
    client_cfg.arch = "aarch64".into();
    client_cfg.max_vms = Some(max_vms);
    let client = NodeClient::new(client_cfg, local_provider, metrics, dialer).with_hooks(hooks);

    let (server_ws, client_ws) = ws_pair();
    let server_shutdown = CancellationToken::new();
    let client_shutdown = CancellationToken::new();

    let h = hub.clone();
    let s_cancel = server_shutdown.clone();
    tokio::spawn(async move {
        let _ = h.accept_session(server_ws, s_cancel).await;
    });

    let c_cancel = client_shutdown.clone();
    tokio::spawn(async move {
        let _ = client.run_session(client_ws, c_cancel).await;
    });

    // Wait for Hello/Welcome handshake to bring the session online.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !hub.is_online() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for NodeSession to come online"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    ConnectedHarness {
        hub,
        provider,
        runner,
        server_shutdown,
        client_shutdown,
    }
}
