#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{Sink, Stream};
use lab_core::{ExecOutput, NodeCapacity, OsFamily, ProviderKind, Resources};
use lab_node::{NodeSession, NodeSessionConfig, RemoteProvider, WsFrame};
use lab_node_worker::{NodeClient, NodeClientConfig};
use lab_tart::node::{
    HostMetrics, NetworkMode, NodeConfig, RealTartRunner, SupervisedRun, TartCli, VncMode,
};
use lab_tart::{
    LocalTartProvider, MacNodeMetricsProbe, RpcError, TartConsoleDialer, TartWelcomeHooks,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;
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
            ..NodeCapacity::default()
        }
    }
}

struct MockVm {
    running: bool,
    resources: Resources,
    guest_files: HashMap<String, Vec<u8>>,
    exit_tx: Option<watch::Sender<bool>>,
    vnc_abort: Option<AbortHandle>,
}

impl MockVm {
    fn stopped(resources: Resources) -> Self {
        Self {
            running: false,
            resources,
            guest_files: HashMap::new(),
            exit_tx: None,
            vnc_abort: None,
        }
    }

    fn stop_runtime(&mut self) {
        self.running = false;
        if let Some(abort) = self.vnc_abort.take() {
            abort.abort();
        }
        if let Some(tx) = self.exit_tx.take() {
            let _ = tx.send(true);
        }
    }
}

/// Stateful in-memory 2-method [`TartCli`] backing a real [`RealTartRunner`] so WS integration
/// tests exercise real ADR-0003 sidecars, JSON parsing, APFS snapshot/revert, staging, and RFB.
pub(crate) struct InMemoryTartCli {
    data_dir: PathBuf,
    tart_home: PathBuf,
    vms: Mutex<HashMap<String, MockVm>>,
    cached_images: Vec<String>,
}

impl Drop for InMemoryTartCli {
    fn drop(&mut self) {
        if let Ok(mut map) = self.vms.lock() {
            for vm in map.values_mut() {
                vm.stop_runtime();
            }
        }
    }
}

impl InMemoryTartCli {
    fn new(data_dir: PathBuf, tart_home: PathBuf) -> Self {
        let mut vms = HashMap::new();
        let default_res = Resources {
            vcpus: 4,
            memory_mib: 8192,
            disk_gib: 50,
        };
        vms.insert(
            "tl-other-mac-9999".into(),
            MockVm::stopped(default_res.clone()),
        );
        vms.insert("personal-dev-vm".into(), MockVm::stopped(default_res));

        // Seed ADR-0003 ownership sidecar for the foreign VM; leave personal-dev-vm unmanaged.
        let meta_dir = data_dir.join("meta");
        std::fs::create_dir_all(&meta_dir).unwrap();
        std::fs::write(
            meta_dir.join("tl-other-mac-9999.json"),
            r#"{"instance_id":"other-labd-instance","oci_image":null,"created_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();

        Self {
            data_dir,
            tart_home,
            vms: Mutex::new(vms),
            cached_images: vec!["ghcr.io/cirruslabs/macos-tahoe-base:latest".into()],
        }
    }

    pub(crate) fn guest_file_bytes(&self, vm: &str, path: &str) -> Option<Vec<u8>> {
        self.vms
            .lock()
            .unwrap()
            .get(vm)
            .and_then(|v| v.guest_files.get(path).cloned())
    }

    fn save_file(&self, vm: &str) -> PathBuf {
        self.tart_home.join("vms").join(vm).join("state.vzvmsave")
    }

    fn state_str(&self, name: &str, vm: &MockVm) -> (&'static str, bool) {
        if vm.running {
            ("running", true)
        } else if self.save_file(name).exists() {
            ("suspended", false)
        } else {
            ("stopped", false)
        }
    }

    fn host_staging_path(&self, vm: &str, guest_share_path: &str) -> PathBuf {
        let fname = Path::new(guest_share_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap();
        self.data_dir.join("xfer").join(vm).join(fname)
    }
}

/// Loopback RFB 3.8 server (VNC DES auth + 4x2 BGRA framebuffer) with raw echo fallback for
/// `TcpBridge` relay tests. Returns `(addr, AbortHandle)` so callers never leak background tasks.
async fn spawn_mock_vnc_server() -> (SocketAddr, AbortHandle) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let abort = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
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
                    let _ = handle_rfb_session(&mut stream).await;
                    return;
                }
                if stream.write_all(&first[..n]).await.is_err() {
                    return;
                }
                let mut buf = [0u8; 4096];
                while let Ok(m) = stream.read(&mut buf).await {
                    if m == 0 || stream.write_all(&buf[..m]).await.is_err() {
                        break;
                    }
                }
            });
        }
    })
    .abort_handle();
    (addr, abort)
}

async fn handle_rfb_session(stream: &mut tokio::net::TcpStream) -> Option<()> {
    stream.write_all(&[1, 2]).await.ok()?;
    if stream.read_u8().await.ok()? != 2 {
        return None;
    }
    let challenge = [0x5au8; 16];
    stream.write_all(&challenge).await.ok()?;
    let mut resp = [0u8; 16];
    stream.read_exact(&mut resp).await.ok()?;
    if resp != lab_rfb::vnc_des_encrypt_challenge(b"mock-vnc-passphrase", &challenge) {
        let _ = stream.write_all(&1u32.to_be_bytes()).await;
        return None;
    }
    stream.write_all(&0u32.to_be_bytes()).await.ok()?;
    stream.read_u8().await.ok()?;

    let mut init = Vec::new();
    init.extend_from_slice(&4u16.to_be_bytes());
    init.extend_from_slice(&2u16.to_be_bytes());
    init.extend_from_slice(&lab_rfb::PixelFormat::bgra32_le().to_wire());
    init.extend_from_slice(&9u32.to_be_bytes());
    init.extend_from_slice(b"mock-tart");
    stream.write_all(&init).await.ok()?;

    while let Ok(msg) = stream.read_u8().await {
        match msg {
            0 => {
                let mut b = [0u8; 19];
                stream.read_exact(&mut b).await.ok()?;
            }
            2 => {
                let _ = stream.read_u8().await.ok()?;
                let cnt = stream.read_u16().await.ok()?;
                let mut b = vec![0u8; usize::from(cnt) * 4];
                stream.read_exact(&mut b).await.ok()?;
            }
            3 => {
                let mut req = [0u8; 9];
                stream.read_exact(&mut req).await.ok()?;
                let mut out = vec![0u8, 0u8];
                out.extend_from_slice(&1u16.to_be_bytes());
                out.extend_from_slice(&0u16.to_be_bytes());
                out.extend_from_slice(&0u16.to_be_bytes());
                out.extend_from_slice(&4u16.to_be_bytes());
                out.extend_from_slice(&2u16.to_be_bytes());
                out.extend_from_slice(&0i32.to_be_bytes());
                for _ in 0..8 {
                    out.extend_from_slice(&[0x10, 0x20, 0x30, 0xff]);
                }
                stream.write_all(&out).await.ok()?;
            }
            4 => {
                let mut b = [0u8; 7];
                stream.read_exact(&mut b).await.ok()?;
            }
            5 => {
                let mut b = [0u8; 5];
                stream.read_exact(&mut b).await.ok()?;
            }
            _ => break,
        }
    }
    Some(())
}

fn ok_out(stdout: String) -> (ExecOutput, bool) {
    (
        ExecOutput {
            exit_code: 0,
            stdout,
            stderr: String::new(),
        },
        false,
    )
}

fn err_out(stderr: impl Into<String>) -> (ExecOutput, bool) {
    (
        ExecOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: stderr.into(),
        },
        false,
    )
}

#[async_trait]
impl TartCli for InMemoryTartCli {
    async fn run(
        &self,
        args: &[String],
        _stdin_bytes: Option<&[u8]>,
        _max_stdout_bytes: usize,
        _timeout: Duration,
    ) -> Result<(ExecOutput, bool), RpcError> {
        match args.first().map(String::as_str) {
            Some("list") => {
                let map = self.vms.lock().unwrap();
                let mut rows = Vec::new();
                for img in &self.cached_images {
                    rows.push(serde_json::json!({
                        "Source": "oci", "Name": img, "Disk": 50, "Size": 18,
                        "State": "stopped", "Running": false
                    }));
                }
                for (name, vm) in map.iter() {
                    let (state, running) = self.state_str(name, vm);
                    rows.push(serde_json::json!({
                        "Source": "local", "Name": name, "Disk": vm.resources.disk_gib,
                        "Size": 20, "State": state, "Running": running
                    }));
                }
                Ok(ok_out(serde_json::to_string(&rows).unwrap()))
            }
            Some("get") => {
                let name = args.get(1).map_or("", String::as_str);
                let map = self.vms.lock().unwrap();
                let Some(vm) = map.get(name) else {
                    return Ok(err_out(format!("VM {name} does not exist")));
                };
                let (state, running) = self.state_str(name, vm);
                Ok(ok_out(
                    serde_json::json!({
                        "CPU": vm.resources.vcpus, "Memory": vm.resources.memory_mib,
                        "Disk": vm.resources.disk_gib, "Size": "20.0",
                        "Display": "1440x900", "Running": running,
                        "State": state, "OS": "macos"
                    })
                    .to_string(),
                ))
            }
            Some("clone") => {
                let src = args.get(1).map_or("", String::as_str);
                let dst = args.get(2).map_or("", String::as_str);
                let mut map = self.vms.lock().unwrap();
                if map.contains_key(dst) {
                    return Ok(err_out(format!("VM {dst} already exists")));
                }
                let cloned = if let Some(s) = map.get(src) {
                    MockVm {
                        running: false,
                        resources: s.resources.clone(),
                        guest_files: s.guest_files.clone(),
                        exit_tx: None,
                        vnc_abort: None,
                    }
                } else if src.contains('/') || self.cached_images.iter().any(|i| i == src) {
                    MockVm::stopped(Resources {
                        vcpus: 4,
                        memory_mib: 8192,
                        disk_gib: 50,
                    })
                } else {
                    return Ok(err_out(format!("VM {src} does not exist")));
                };
                map.insert(dst.to_owned(), cloned);
                Ok(ok_out(String::new()))
            }
            Some("set") => {
                let name = args.get(1).map_or("", String::as_str);
                let mut map = self.vms.lock().unwrap();
                let Some(vm) = map.get_mut(name) else {
                    return Ok(err_out(format!("VM {name} does not exist")));
                };
                let mut i = 2;
                while i < args.len() {
                    match args[i].as_str() {
                        "--cpu" => {
                            vm.resources.vcpus = args[i + 1].parse().unwrap();
                            i += 2;
                        }
                        "--memory" => {
                            vm.resources.memory_mib = args[i + 1].parse().unwrap();
                            i += 2;
                        }
                        "--disk-size" => {
                            vm.resources.disk_gib = args[i + 1].parse().unwrap();
                            i += 2;
                        }
                        "--display" => i += 2,
                        _ => i += 1,
                    }
                }
                Ok(ok_out(String::new()))
            }
            Some("delete") => {
                let name = args.get(1).map_or("", String::as_str);
                let mut map = self.vms.lock().unwrap();
                let Some(mut vm) = map.remove(name) else {
                    return Ok(err_out(format!("VM {name} does not exist")));
                };
                vm.stop_runtime();
                let _ = std::fs::remove_file(self.save_file(name));
                Ok(ok_out(String::new()))
            }
            Some("rename") => {
                let old = args.get(1).map_or("", String::as_str);
                let new = args.get(2).map_or("", String::as_str);
                let mut map = self.vms.lock().unwrap();
                let Some(vm) = map.remove(old) else {
                    return Ok(err_out(format!("VM {old} does not exist")));
                };
                map.insert(new.to_owned(), vm);
                Ok(ok_out(String::new()))
            }
            Some("stop") => {
                let name = args.last().map_or("", String::as_str);
                let mut map = self.vms.lock().unwrap();
                let Some(vm) = map.get_mut(name) else {
                    return Ok(err_out(format!("VM {name} does not exist")));
                };
                vm.stop_runtime();
                Ok(ok_out(String::new()))
            }
            Some("suspend") => {
                let name = args.get(1).map_or("", String::as_str);
                let save_path = self.save_file(name);
                {
                    let mut map = self.vms.lock().unwrap();
                    let Some(vm) = map.get_mut(name) else {
                        return Ok(err_out(format!("VM {name} does not exist")));
                    };
                    if let Some(parent) = save_path.parent() {
                        std::fs::create_dir_all(parent).unwrap();
                    }
                    std::fs::write(&save_path, b"saved-ram").unwrap();
                    vm.stop_runtime();
                }
                Ok(ok_out(String::new()))
            }
            Some("ip") => {
                let name = args.last().map_or("", String::as_str);
                let map = self.vms.lock().unwrap();
                let running = map.get(name).is_some_and(|v| v.running);
                Ok(if running {
                    ok_out("192.168.64.12\n".into())
                } else {
                    err_out("not running")
                })
            }
            Some("exec") => {
                let name = args.get(1).map_or("", String::as_str);
                let prog = args.get(2).map_or("", String::as_str);
                if prog == "/usr/sbin/screencapture" {
                    return Ok(err_out("TCC required"));
                }
                if prog == "/bin/sh" && args.get(3).map(String::as_str) == Some("-c") {
                    let script = args.get(4).map_or("", String::as_str);
                    if script.contains("if [ -f \"$1\" ]") {
                        let staged = self.host_staging_path(name, &args[6]);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt as _;
                            let mode = tokio::fs::metadata(&staged)
                                .await
                                .unwrap()
                                .permissions()
                                .mode()
                                & 0o777;
                            assert_eq!(mode, 0o600, "staged push file must be 0600, got {mode:o}");
                        }
                        let bytes = tokio::fs::read(&staged).await.unwrap();
                        let mut map = self.vms.lock().unwrap();
                        let Some(vm) = map.get_mut(name) else {
                            return Ok(err_out(format!("VM {name} does not exist")));
                        };
                        vm.guest_files.insert(args[7].clone(), bytes);
                        return Ok(ok_out(String::new()));
                    }
                    if script.contains("if [ -d \"$2\" ]") {
                        let bytes = {
                            let map = self.vms.lock().unwrap();
                            let Some(vm) = map.get(name) else {
                                return Ok(err_out(format!("VM {name} does not exist")));
                            };
                            match vm.guest_files.get(&args[6]) {
                                Some(b) => b.clone(),
                                None => return Ok(err_out(format!("No such file: {}", args[6]))),
                            }
                        };
                        let staged = self.host_staging_path(name, &args[8]);
                        tokio::fs::write(&staged, &bytes).await.unwrap();
                        return Ok(ok_out(String::new()));
                    }
                }
                let running = self
                    .vms
                    .lock()
                    .unwrap()
                    .get(name)
                    .is_some_and(|v| v.running);
                if !running {
                    return Ok(err_out(format!("VM {name} is not running")));
                }
                let rest = if args.len() > 3 {
                    args[3..].join(" ")
                } else {
                    String::new()
                };
                Ok(ok_out(format!("{prog} {rest}")))
            }
            _ => Ok(ok_out(String::new())),
        }
    }

    async fn spawn_supervised(
        &self,
        backend_ref: &str,
        _args: &[String],
    ) -> Result<SupervisedRun, RpcError> {
        let (vnc_addr, vnc_abort) = spawn_mock_vnc_server().await;
        let _ = std::fs::remove_file(self.save_file(backend_ref));
        let (exit_tx, exit_rx) = watch::channel(false);
        let (kill_tx, _kill_rx) = oneshot::channel();
        {
            let mut map = self.vms.lock().unwrap();
            let Some(vm) = map.get_mut(backend_ref) else {
                vnc_abort.abort();
                return Err(RpcError::not_found(backend_ref));
            };
            vm.running = true;
            vm.exit_tx = Some(exit_tx);
            vm.vnc_abort = Some(vnc_abort);
        }
        Ok(SupervisedRun {
            vnc_addr,
            vnc_password: "mock-vnc-passphrase".into(),
            kill_tx: Some(kill_tx),
            exit_rx,
        })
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
    _root: TempDir,
    pub hub: Arc<NodeSession>,
    pub provider: RemoteProvider,
    pub runner: Arc<RealTartRunner>,
    pub cli: Arc<InMemoryTartCli>,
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
    let root = TempDir::new().unwrap();
    let data_dir = root.path().join("data");
    let tart_home = root.path().join("tart-home");

    let session_cfg = NodeSessionConfig::new("mac-node", "MacBook Pro", "labd-instance-a")
        .with_expected_provider(ProviderKind::Tart)
        .with_max_vms(Some(max_vms))
        .with_memory_reserve_mib(8192);
    let hub = Arc::new(NodeSession::new(session_cfg));
    let provider = RemoteProvider::new(hub.clone(), ProviderKind::Tart, 30);

    let cli = Arc::new(InMemoryTartCli::new(data_dir.clone(), tart_home.clone()));
    let mut node_cfg = test_node_config(max_vms);
    node_cfg.data_dir = data_dir;
    node_cfg.suspendable = suspendable;
    let runner =
        Arc::new(RealTartRunner::with_cli(&node_cfg, cli.clone()).with_tart_home(tart_home));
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

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !hub.is_online() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for NodeSession to come online"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    ConnectedHarness {
        _root: root,
        hub,
        provider,
        runner,
        cli,
        server_shutdown,
        client_shutdown,
    }
}
